import { createHash } from 'node:crypto'
import { constants } from 'node:fs'
import { open as openAsync, realpath } from 'node:fs/promises'
import { basename, extname, isAbsolute, relative, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const MAX_DEFAULT_ENTRIES = 256
const MAX_DEFAULT_IMAGE_BYTES = 20 * 1024 * 1024
const MAX_IMAGES_PER_MESSAGE = 16
const STREAM_CHUNK_BYTES = 64 * 1024
const OPEN_NOFOLLOW_FLAGS = constants.O_RDONLY | (constants.O_NOFOLLOW ?? 0)
const IS_WIN32 = process.platform === 'win32'

const IMAGE_EXTENSIONS = new Set([
  '.png',
  '.jpg',
  '.jpeg',
  '.webp',
  '.gif',
  '.heic',
  '.heif',
])

const HEIC_BRANDS = new Set(['heic', 'heix', 'hevc', 'hevx', 'mif1', 'msf1', 'avif'])

const FENCE_OPEN = /^\s*(`{3,}|~{3,})/

/**
 * Verifies real binary raster image magic bytes so renamed non-image files
 * (e.g. `.env`, keys, SVG, scripts) can never be served as image attachments.
 */
export function detectRasterMediaType(header) {
  if (!header || header.length < 12) return null
  // PNG: 89 50 4E 47 0D 0A 1A 0A
  if (
    header[0] === 0x89 && header[1] === 0x50 && header[2] === 0x4e && header[3] === 0x47 &&
    header[4] === 0x0d && header[5] === 0x0a && header[6] === 0x1a && header[7] === 0x0a
  ) {
    return 'image/png'
  }
  // JPEG: FF D8 FF
  if (header[0] === 0xff && header[1] === 0xd8 && header[2] === 0xff) {
    return 'image/jpeg'
  }
  // GIF: GIF87a / GIF89a
  if (
    header[0] === 0x47 && header[1] === 0x49 && header[2] === 0x46 && header[3] === 0x38 &&
    (header[4] === 0x37 || header[4] === 0x39) && header[5] === 0x61
  ) {
    return 'image/gif'
  }
  // WebP: RIFF....WEBP
  if (
    header[0] === 0x52 && header[1] === 0x49 && header[2] === 0x46 && header[3] === 0x46 &&
    header[8] === 0x57 && header[9] === 0x45 && header[10] === 0x42 && header[11] === 0x50
  ) {
    return 'image/webp'
  }
  // HEIC/HEIF/AVIF: ....ftyp<brand>
  if (
    header[4] === 0x66 && header[5] === 0x74 && header[6] === 0x79 && header[7] === 0x70
  ) {
    const brand = header.subarray(8, 12).toString('ascii')
    if (HEIC_BRANDS.has(brand)) return 'image/heic'
  }
  return null
}

function parseStandaloneImageLine(line) {
  const trimmed = line.trim()
  if (!trimmed.startsWith('![') || !trimmed.endsWith(')')) return null
  let depth = 0
  let closeBracket = -1
  for (let i = 1; i < trimmed.length; i += 1) {
    const ch = trimmed[i]
    if (ch === '\\' && i + 1 < trimmed.length) {
      i += 1
      continue
    }
    if (ch === '[') depth += 1
    else if (ch === ']') {
      depth -= 1
      if (depth === 0) {
        closeBracket = i
        break
      }
    }
  }
  if (closeBracket === -1 || trimmed[closeBracket + 1] !== '(') return null
  const alt = trimmed.slice(2, closeBracket)
  const rawDest = trimmed.slice(closeBracket + 2, -1).trim()
  if (!rawDest) return null
  return { alt, rawDest }
}

function parseMarkdownImageTarget(rawDest) {
  let target = rawDest
  if (target.startsWith('<')) {
    const end = target.indexOf('>')
    if (end === -1) return null
    target = target.slice(1, end).trim()
  } else {
    const titleMatch = target.match(/^(.+?)\s+(?:"[^"]*"|'[^']*'|\([^)]*\))$/)
    if (titleMatch) target = titleMatch[1].trim()
  }
  if (!target) return null
  if (/^(?:https?|data|mailto):/i.test(target)) return null
  if (/^file:/i.test(target)) {
    try {
      const parsed = new URL(target)
      if (parsed.hostname && parsed.hostname.toLowerCase() !== 'localhost') return null
      return { path: fileURLToPath(parsed), isExplicitAbsolute: true }
    } catch {
      return null
    }
  }
  let decoded = target
  if (decoded.includes('%')) {
    try {
      decoded = decodeURIComponent(decoded)
    } catch {
      decoded = target
    }
  }
  return { path: decoded, isExplicitAbsolute: isAbsolute(decoded) }
}

function isContainedPath(realTarget, realRoot) {
  const lhs = IS_WIN32 ? realTarget.toLowerCase() : realTarget
  const rhs = IS_WIN32 ? realRoot.toLowerCase() : realRoot
  if (lhs === rhs) return false
  const rel = relative(rhs, lhs)
  return rel !== '' && !rel.startsWith('..') && !isAbsolute(rel)
}

function sanitizeDisplayName(value, fallback) {
  let cleaned = ''
  let count = 0
  for (const ch of (typeof value === 'string' ? value : '')) {
    const code = ch.codePointAt(0)
    if (code <= 0x1f || code === 0x7f || ch === '/' || ch === '\\') continue
    cleaned += ch
    count += 1
    if (count >= 128) break
  }
  const trimmed = cleaned.trim()
  return trimmed || fallback
}

function notFoundError() {
  const error = new Error('attachment unavailable')
  error.code = 'ENOENT'
  return error
}

/**
 * Inspects and stream-hashes a regular raster image file asynchronously without
 * holding the full file in memory or blocking the Node.js event loop.
 */
async function probeAndHashRasterImage(realPath, maxBytes, signal) {
  const handle = await openAsync(realPath, OPEN_NOFOLLOW_FLAGS)
  try {
    signal?.throwIfAborted?.()
    const info = await handle.stat()
    if (!info.isFile() || info.size <= 0 || info.size > maxBytes) return null

    const chunk = Buffer.allocUnsafe(Math.min(STREAM_CHUNK_BYTES, info.size + 1))
    const hash = createHash('sha256')
    let total = 0
    let mediaType = null

    while (true) {
      signal?.throwIfAborted?.()
      const { bytesRead } = await handle.read(chunk, 0, chunk.length, total)
      if (bytesRead === 0) break
      if (total === 0) {
        mediaType = detectRasterMediaType(chunk.subarray(0, bytesRead))
        if (!mediaType) return null
      }
      total += bytesRead
      if (total > maxBytes) return null
      hash.update(chunk.subarray(0, bytesRead))
    }

    if (total === 0 || total !== info.size || !mediaType) return null
    return {
      attachmentId: `sha256:${hash.digest('hex')}`,
      mediaType,
      size: info.size,
      mtimeMs: info.mtimeMs,
    }
  } finally {
    await handle.close()
  }
}

async function readVerifiedImageAsync(realPath, maxBytes, expectedAttachmentId, signal) {
  const handle = await openAsync(realPath, OPEN_NOFOLLOW_FLAGS)
  try {
    signal?.throwIfAborted?.()
    const info = await handle.stat()
    if (!info.isFile() || info.size <= 0 || info.size > maxBytes) return null
    const buf = Buffer.allocUnsafe(info.size + 1)
    let total = 0
    while (total < buf.length) {
      signal?.throwIfAborted?.()
      const { bytesRead } = await handle.read(buf, total, buf.length - total, total)
      if (bytesRead === 0) break
      total += bytesRead
    }
    if (total === 0 || total > maxBytes || total !== info.size) return null
    const data = buf.subarray(0, total)
    const mediaType = detectRasterMediaType(data)
    if (!mediaType) return null
    const actualId = `sha256:${createHash('sha256').update(data).digest('hex')}`
    if (actualId !== expectedAttachmentId) return null
    return { data, mediaType }
  } finally {
    await handle.close()
  }
}

/**
 * Session-scoped registry that asynchronously promotes local raster image
 * Markdown references (`![alt](path)`) in assistant replies into standard
 * RFC v1 `attachment` blocks served through `attachment.open/pull/close`.
 *
 * Security invariants:
 * - Only assistant-emitted references are registered, scoped by `session_id`
 *   and content hash (`sha256:`); clients never supply filesystem paths.
 * - Relative paths are strictly confined to `workspaceRoot`.
 * - Explicit absolute / `file://` paths are verified by extension allowlist,
 *   `O_NOFOLLOW` regular-file `fstat`, binary raster magic bytes, and byte cap.
 * - All filesystem reads and SHA-256 hashing are asynchronous.
 */
export function createWorkspaceImageRegistry({
  maxEntries = MAX_DEFAULT_ENTRIES,
  maxBytes = MAX_DEFAULT_IMAGE_BYTES,
  maxPerMessage = MAX_IMAGES_PER_MESSAGE,
} = {}) {
  /** @type {Map<string, { realPath: string, mediaType: string, bytes: number, name: string }>} */
  const entries = new Map()
  /** @type {Map<string, { mtimeMs: number, size: number, mediaType: string, attachmentId: string }>} */
  const digestCache = new Map()

  function remember(key, record) {
    if (entries.has(key)) entries.delete(key)
    entries.set(key, record)
    while (entries.size > maxEntries) {
      const oldest = entries.keys().next().value
      if (oldest === undefined) break
      entries.delete(oldest)
    }
  }

  function rememberDigest(realTarget, record) {
    if (digestCache.has(realTarget)) digestCache.delete(realTarget)
    digestCache.set(realTarget, record)
    while (digestCache.size > maxEntries) {
      const oldest = digestCache.keys().next().value
      if (oldest === undefined) break
      digestCache.delete(oldest)
    }
  }

  async function resolveAndRegister(sessionId, workspaceRoot, rawDest, altText, signal) {
    if (typeof sessionId !== 'string' || !sessionId) return null
    const parsed = parseMarkdownImageTarget(rawDest)
    if (!parsed) return null
    if (!IMAGE_EXTENSIONS.has(extname(parsed.path).toLowerCase())) return null

    let realTarget
    try {
      if (parsed.isExplicitAbsolute) {
        realTarget = await realpath(parsed.path)
      } else {
        if (typeof workspaceRoot !== 'string' || !workspaceRoot) return null
        const realRoot = await realpath(workspaceRoot)
        const candidate = resolve(realRoot, parsed.path)
        realTarget = await realpath(candidate)
        if (!isContainedPath(realTarget, realRoot)) return null
      }
    } catch {
      return null
    }
    if (!IMAGE_EXTENSIONS.has(extname(realTarget).toLowerCase())) return null

    let attachmentId
    let mediaType
    let size
    try {
      const handle = await openAsync(realTarget, OPEN_NOFOLLOW_FLAGS)
      let info
      try {
        info = await handle.stat()
      } finally {
        await handle.close()
      }
      if (!info.isFile() || info.size <= 0 || info.size > maxBytes) return null
      const cached = digestCache.get(realTarget)
      if (cached && cached.mtimeMs === info.mtimeMs && cached.size === info.size) {
        attachmentId = cached.attachmentId
        mediaType = cached.mediaType
        size = cached.size
        rememberDigest(realTarget, cached)
      } else {
        const probed = await probeAndHashRasterImage(realTarget, maxBytes, signal)
        if (!probed) return null
        attachmentId = probed.attachmentId
        mediaType = probed.mediaType
        size = probed.size
        rememberDigest(realTarget, probed)
      }
    } catch (error) {
      if (signal?.aborted || error?.name === 'AbortError') throw error
      return null
    }

    const fallbackName = sanitizeDisplayName(basename(realTarget), 'image')
    const name = sanitizeDisplayName(altText, fallbackName)
    remember(`${sessionId}\0${attachmentId}`, {
      realPath: realTarget,
      mediaType,
      bytes: size,
      name: fallbackName,
    })

    return {
      type: 'attachment',
      media_type: mediaType,
      name,
      size,
      available: true,
      native: {
        attachment_id: attachmentId,
        media_type: mediaType,
        bytes: size,
        name: fallbackName,
      },
    }
  }

  async function splitTextBlock(text, sessionId, workspaceRoot, budget, signal) {
    if (typeof text !== 'string' || !text.includes('![')) return null
    const lines = text.split('\n')
    const blocks = []
    let buffer = []
    let fenceChar = null
    let fenceLen = 0
    let promoted = false

    const flushBuffer = () => {
      const joined = buffer.join('\n').trim()
      buffer = []
      if (joined.length > 0) blocks.push({ type: 'text', text: joined })
    }

    for (const line of lines) {
      if (fenceChar === null) {
        const openMatch = line.match(FENCE_OPEN)
        if (openMatch) {
          fenceChar = openMatch[1][0]
          fenceLen = openMatch[1].length
          buffer.push(line)
          continue
        }
      } else {
        const closeRe = new RegExp(`^\\s*${fenceChar}{${fenceLen},}\\s*$`)
        if (closeRe.test(line)) {
          fenceChar = null
          fenceLen = 0
        }
        buffer.push(line)
        continue
      }

      if (budget.remainingCount > 0) {
        const parsed = parseStandaloneImageLine(line)
        if (parsed) {
          const attachment = await resolveAndRegister(
            sessionId,
            workspaceRoot,
            parsed.rawDest,
            parsed.alt,
            signal,
          )
          if (attachment) {
            const addedBytes = Buffer.byteLength(JSON.stringify(attachment)) - Buffer.byteLength(line)
            if (budget.remainingBytes === null || addedBytes <= budget.remainingBytes) {
              promoted = true
              budget.remainingCount -= 1
              if (budget.remainingBytes !== null && addedBytes > 0) {
                budget.remainingBytes -= addedBytes
              }
              flushBuffer()
              blocks.push(attachment)
              continue
            }
          }
        }
      }
      buffer.push(line)
    }

    if (!promoted) return null
    flushBuffer()
    return blocks
  }

  async function promoteMessage(message, sessionId, workspaceRoot, { remainingBytes = null, signal } = {}) {
    if (!message || message.role !== 'assistant') return message
    if (!Array.isArray(message.blocks) || message.blocks.length === 0) return message
    const budget = { remainingCount: maxPerMessage, remainingBytes }
    let changed = false
    const nextBlocks = []
    for (const block of message.blocks) {
      if (block?.type === 'text' && typeof block.text === 'string') {
        const expanded = await splitTextBlock(block.text, sessionId, workspaceRoot, budget, signal)
        if (expanded) {
          changed = true
          nextBlocks.push(...expanded)
          continue
        }
      }
      nextBlocks.push(block)
    }
    if (!changed) return message
    const nextText = nextBlocks
      .filter(block => block?.type === 'text' && typeof block.text === 'string')
      .map(block => block.text)
      .join('\n\n')
    return { ...message, text: nextText, blocks: nextBlocks }
  }

  async function promoteMessages(messages, sessionId, workspaceRoot, { maxSerializedBytes = null, signal } = {}) {
    if (!Array.isArray(messages) || messages.length === 0) return messages
    let remainingBytes = null
    if (Number.isSafeInteger(maxSerializedBytes) && maxSerializedBytes > 0) {
      const currentBytes = Buffer.byteLength(JSON.stringify(messages))
      remainingBytes = Math.max(0, maxSerializedBytes - currentBytes)
    }
    let changed = false
    const next = []
    for (const message of messages) {
      const before = remainingBytes === null ? 0 : Buffer.byteLength(JSON.stringify(message))
      const updated = await promoteMessage(message, sessionId, workspaceRoot, { remainingBytes, signal })
      if (updated !== message) {
        changed = true
        if (remainingBytes !== null) {
          const delta = Buffer.byteLength(JSON.stringify(updated)) - before
          if (delta > 0) remainingBytes = Math.max(0, remainingBytes - delta)
        }
      }
      next.push(updated)
    }
    return changed ? next : messages
  }

  function lookup(sessionId, attachmentId) {
    if (typeof sessionId !== 'string' || typeof attachmentId !== 'string') return null
    const key = `${sessionId}\0${attachmentId}`
    const record = entries.get(key)
    if (!record) return null
    entries.delete(key)
    entries.set(key, record)
    return record
  }

  async function readImage(sessionId, attachmentId, signal) {
    const key = `${sessionId}\0${attachmentId}`
    const record = lookup(sessionId, attachmentId)
    if (!record) return null
    let verified
    try {
      const currentReal = await realpath(record.realPath)
      verified = await readVerifiedImageAsync(currentReal, maxBytes, attachmentId, signal)
    } catch (error) {
      if (signal?.aborted || error?.name === 'AbortError') throw error
      if (error?.code === 'ENOENT') throw error
      throw notFoundError()
    }
    if (!verified) {
      entries.delete(key)
      throw notFoundError()
    }
    return { data: verified.data, mediaType: verified.mediaType, name: record.name }
  }

  return { promoteMessage, promoteMessages, lookup, readImage }
}
