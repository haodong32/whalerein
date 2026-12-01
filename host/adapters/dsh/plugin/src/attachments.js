// Native attachment handles exposed over the private Hub bridge.
//
// The bridge only carries bytes that DSH already authorized for this profile.
// Media types are normalized here, for every attachment kind, because Core
// rejects an empty Host media type and a cached empty value would make the
// attachment permanently undownloadable.
import { createHash, randomBytes } from 'node:crypto'

export const FALLBACK_MEDIA_TYPE = 'application/octet-stream'
export const MAX_MEDIA_TYPE_BYTES = 128

/**
 * Normalize one DSH media type.
 *
 * Valid values are the ASCII token grammar DSH itself projects: 1..128 bytes
 * of alphanumerics plus `/ + - . _`. Anything else (including an empty string
 * or parameters such as `; charset=binary`) falls back to octet-stream.
 */
export function normalizeMediaType(value) {
  if (typeof value !== 'string' || value.length === 0 || value.length > MAX_MEDIA_TYPE_BYTES) {
    return FALLBACK_MEDIA_TYPE
  }
  return /^[A-Za-z0-9/+._-]+$/.test(value) ? value : FALLBACK_MEDIA_TYPE
}

/**
 * Create the three attachment operations the bridge forwards.
 *
 * @param {() => object|null} getService resolves DSH's attachment service.
 */
export function createAttachmentHandles(getService) {
  const handles = new Map()

  function attachmentService() {
    const service = getService()
    return service && typeof service.readImage === 'function' ? service : null
  }

  async function openAttachment(encoded) {
    const service = attachmentService()
    if (!service) throw new Error('attachments unavailable')
    let ref
    try {
      ref = JSON.parse(encoded)
    } catch {
      throw new Error('invalid attachment reference')
    }
    const mediaType = normalizeMediaType(ref?.mediaType)
    const handle = randomBytes(16).toString('hex')
    // DSH reports intrinsic dimensions only for image content. They keep an
    // image on the image reader when its media type was unusable and has
    // already been normalized to the fallback.
    const hasDimensions = Number.isFinite(ref?.width) && Number.isFinite(ref?.height)
    const isImage = mediaType.startsWith('image/') || hasDimensions
    if (isImage) {
      const stored = await service.readImage(ref)
      const data = stored?.data
      if (!(data instanceof Uint8Array)) throw new Error('attachment read failed')
      handles.set(handle, { data, offset: 0, total: data.length, hash: createHash('sha256') })
      return {
        handle,
        media_type: mediaType,
        name: typeof ref.name === 'string' ? ref.name : '',
        size: data.length,
      }
    }
    if (typeof service.readFileStream !== 'function') throw new Error('file attachments unavailable')
    const iterator = service.readFileStream(ref)[Symbol.asyncIterator]()
    const total = Number.isSafeInteger(ref?.bytes) && ref.bytes >= 0 ? ref.bytes : 0
    handles.set(handle, { iterator, pending: null, offset: 0, total, hash: createHash('sha256') })
    return {
      handle,
      media_type: mediaType,
      name: typeof ref?.name === 'string' ? ref.name : '',
      size: total,
    }
  }

  async function pullAttachment(handle, offset, length) {
    const entry = handles.get(handle)
    if (!entry) throw new Error('attachment handle is not open')
    const limit = Math.max(1, Math.min(8 * 1024 * 1024, Number(length) || 8 * 1024 * 1024))
    let chunk
    if (entry.data) {
      if (offset !== entry.offset) throw new Error('attachment offset mismatch')
      chunk = entry.data.subarray(offset, Math.min(entry.data.length, offset + limit))
      entry.offset += chunk.length
      entry.hash.update(chunk)
      const final = entry.offset >= entry.data.length
      return {
        data: Buffer.from(chunk).toString('base64'),
        offset,
        final,
        total_size: entry.total,
        ...(final ? { sha256: entry.hash.digest('hex') } : {}),
      }
    }
    if (offset !== entry.offset) throw new Error('attachment offset mismatch')
    const parts = []
    let count = 0
    while (count < limit) {
      if (entry.pending === undefined) break
      if (entry.pending === null) {
        const next = await entry.iterator.next()
        entry.pending = next.done ? undefined : next.value
        if (entry.pending === undefined) break
      }
      const value = entry.pending
      entry.pending = null
      const take = value.subarray(0, limit - count)
      parts.push(take)
      count += take.length
      if (take.length < value.length) {
        entry.pending = value.subarray(take.length)
        break
      }
    }
    chunk = Buffer.concat(parts.map(part => Buffer.from(part)))
    entry.offset += chunk.length
    entry.hash.update(chunk)
    const final = entry.pending === undefined
    return {
      data: chunk.toString('base64'),
      offset,
      final,
      total_size: entry.total,
      ...(final ? { sha256: entry.hash.digest('hex') } : {}),
    }
  }

  async function closeAttachment(handle, cancel) {
    const entry = handles.get(handle)
    if (!entry) return { closed: false, cancelled: false }
    handles.delete(handle)
    if (entry.iterator && typeof entry.iterator.return === 'function') {
      await entry.iterator.return()
    }
    return { closed: true, cancelled: cancel === true }
  }

  return {
    openAttachment,
    pullAttachment,
    closeAttachment,
    get size() { return handles.size },
  }
}