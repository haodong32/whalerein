import { createHash } from 'node:crypto'
import { closeSync, constants, fstatSync, openSync, readSync, realpathSync } from 'node:fs'
import { open as openAsync, realpath } from 'node:fs/promises'
import { basename, extname, isAbsolute, relative, resolve, sep } from 'node:path'
import { fileURLToPath } from 'node:url'

const MAX_DEFAULT_ENTRIES = 256
const MAX_DEFAULT_IMAGE_BYTES = 20 * 1024 * 1024
const MAX_IMAGES_PER_MESSAGE = 16
const OPEN_NOFOLLOW_FLAGS = constants.O_RDONLY | (constants.O_NOFOLLOW ?? 0)
const IS_WIN32 = process.platform === 'win32'

const IMAGE_MEDIA_TYPES = new Map([
  ['.png', 'image/png'],
  ['.jpg', 'image/jpeg'],
  ['.jpeg', 'image/jpeg'],
  ['.webp', 'image/webp'],
  ['.gif', 'image/gif'],
  ['.heic', 'image/heic'],
])

const FENCE_OPEN = /^\s*(`{3,}|~{3,})/

function parseStandaloneImageLine(line) {
  const trimmed = line.trim()
  if (!trimmed.startsWith('![') || !trimmed.endsWith(')')) return null
  // Find the matching `](` delimiter for alt text.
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
    // Strip optional Markdown title after whitespace: ![alt](/path.png "title")
    const titleMatch = target.match(/^(.+?)\s+(?:"[^"]*"|'[^']*'|\([^)]*\))$/)
    if (titleMatch) target = titleMatch[1].trim()
  }
  if (!target) return null
  if (/^(?:https?|data|mailto):/i.test(target)) return null
  if (/^file:/i.test(target)) {
    try {
      const parsed = new URL(target)
      // Reject remote UNC hostnames (e.g. file://attacker/share/a.png on Windows).
      if (parsed.hostname && parsed.hostname.toLowerCase() !== 'localhost') return null
      return fileURLToPath(parsed)
    } catch {
      return null
    }
  }
  if (target.includes('%')) {
    try {
      return decodeURIComponent(target)
    } catch {
      return target
    }
  }
  return target
}

function isContainedPath(realTarget, realRoot) {
  const lhs = IS_WIN32 ? realTarget.toLowerCase() : realTarget
  const rhs = IS_WIN32 ? realRoot.toLowerCase() : realRoot
  if (lhs === rhs) return false
  const rel = relative(rhs, lhs)
  return rel !== '' && !rel.startsWith('..') && !isAbsolute(rel)
}

function mediaTypeForPath(filePath) {
  return IMAGE_MEDIA_TYPES.get(extname(filePath).toLowerCase()) ?? null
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

function readBoundedSync(realPath, maxBytes) {
  const fd = openSync(realPath, OPEN_NOFOLLOW_FLAGS)
  try {
    const info = fstatSync(fd)
    if (!info.isFile() || info.size <= 0 || info.size > maxBytes) return null
    const buf = Buffer.allocUnsafe(info.size + 1)
    let total = 0
    while (total < buf.length) {
      const n = readSync(fd, buf, total, buf.length - total, total)
      if (n === 0) break
      total += n
    }
    if (total === 0 || total > maxBytes || total !== info.size) return null
    return { bytes: buf.subarray(0, total), info }
  } finally {
    closeSync(fd)
  }
}

async function readBoundedAsync(realPath, maxBytes, signal) {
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
    return buf.subarray(0, total)
  } finally {
    await handle.close()
  }
}

function notFoundError() {
  const error = new Error('attachment unavailable')
  error.code = 'ENOENT'
  return error
}

/**
 * Session-scoped, workspace-sandboxed registry for local raster images
 * referenced via Markdown `![alt](path)` in assistant replies.
 *
 * Promoted images become standard RFC v1 `attachment` blocks whose `native`
 * payload carries `attachment_id: "sha256:..."`, so they flow through the
 * existing `attachment.open/pull/close` RPC, Core LRU cache, and client
 * inline image viewers with zero protocol changes.
 */
export function createWorkspaceImageRegistry({
  maxEntries = MAX_DEFAULT_ENTRIES,
  maxBytes = MAX_DEFAULT_IMAGE_BYTES,
  maxPerMessage = MAX_IMAGES_PER_MESSAGE,
} = {}) {
  /** @type {Map<string, { realPath: string, realRoot: string, mediaType: string, bytes: number, name: string }>} */
  const entries = new Map()
  /** @type {Map<string, { mtimeMs: number, size: number, attachmentId: string }>} */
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

  function resolveAndRegister(sessionId, workspaceRoot, rawDest, altText) {
    if (typeof sessionId !== 'string' || !sessionId) return null
    if (typeof workspaceRoot !== 'string' || !workspaceRoot) return null
    const parsedPath = parseMarkdownImageTarget(rawDest)
    if (!parsedPath) return null

    let realRoot
    let realTarget
    try {
      realRoot = realpathSync(workspaceRoot)
      const candidate = isAbsolute(parsedPath) ? parsedPath : resolve(realRoot, parsedPath)
      realTarget = realpathSync(candidate)
      if (!isContainedPath(realTarget, realRoot)) return null
    } catch {
      return null
    }
    const mediaType = mediaTypeForPath(realTarget)
    if (!mediaType) return null

    let attachmentId
    let size
    let mtimeMs
    try {
      const fd = openSync(realTarget, OPEN_NOFOLLOW_FLAGS)
      let info
      try {
        info = fstatSync(fd)
      } finally {
        closeSync(fd)
      }
      if (!info.isFile() || info.size <= 0 || info.size > maxBytes) return null
      size = info.size
      mtimeMs = info.mtimeMs
    } catch {
      return null
    }

    const cached = digestCache.get(realTarget)
    if (cached && cached.mtimeMs === mtimeMs && cached.size === size) {
      attachmentId = cached.attachmentId
      rememberDigest(realTarget, cached)
    } else {
      let read
      try {
        read = readBoundedSync(realTarget, maxBytes)
      } catch {
        return null
      }
      if (!read) return null
      size = read.info.size
      mtimeMs = read.info.mtimeMs
      attachmentId = `sha256:${createHash('sha256').update(read.bytes).digest('hex')}`
      rememberDigest(realTarget, { mtimeMs, size, attachmentId })
    }

    const fallbackName = sanitizeDisplayName(basename(realTarget), 'image')
    const name = sanitizeDisplayName(altText, fallbackName)
    const key = `${sessionId}\0${attachmentId}`
    remember(key, {
      realPath: realTarget,
      realRoot,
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

  function splitTextBlock(text, sessionId, workspaceRoot, budget) {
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
          const attachment = resolveAndRegister(sessionId, workspaceRoot, parsed.rawDest, parsed.alt)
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

  function promoteMessage(message, sessionId, workspaceRoot, { remainingBytes = null } = {}) {
    if (!message || message.role !== 'assistant' || !workspaceRoot) return message
    if (!Array.isArray(message.blocks) || message.blocks.length === 0) return message
    const budget = { remainingCount: maxPerMessage, remainingBytes }
    let changed = false
    const nextBlocks = []
    for (const block of message.blocks) {
      if (block?.type === 'text' && typeof block.text === 'string') {
        const expanded = splitTextBlock(block.text, sessionId, workspaceRoot, budget)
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

  function promoteMessages(messages, sessionId, workspaceRoot, { maxSerializedBytes = null } = {}) {
    if (!Array.isArray(messages) || messages.length === 0 || !workspaceRoot) return messages
    let remainingBytes = null
    if (Number.isSafeInteger(maxSerializedBytes) && maxSerializedBytes > 0) {
      const currentBytes = Buffer.byteLength(JSON.stringify(messages))
      // Leave conservative slack for wrapper/envelope overhead.
      remainingBytes = Math.max(0, maxSerializedBytes - currentBytes)
    }
    let changed = false
    const next = messages.map(message => {
      const before = remainingBytes === null ? 0 : Buffer.byteLength(JSON.stringify(message))
      const updated = promoteMessage(message, sessionId, workspaceRoot, { remainingBytes })
      if (updated !== message) {
        changed = true
        if (remainingBytes !== null) {
          const delta = Buffer.byteLength(JSON.stringify(updated)) - before
          if (delta > 0) remainingBytes = Math.max(0, remainingBytes - delta)
        }
      }
      return updated
    })
    return changed ? next : messages
  }

  function lookup(sessionId, attachmentId) {
    if (typeof sessionId !== 'string' || typeof attachmentId !== 'string') return null
    const key = `${sessionId}\0${attachmentId}`
    const record = entries.get(key)
    if (!record) return null
    // Refresh LRU recency on access.
    entries.delete(key)
    entries.set(key, record)
    return record
  }

  async function readImage(sessionId, attachmentId, signal) {
    const key = `${sessionId}\0${attachmentId}`
    const record = lookup(sessionId, attachmentId)
    if (!record) return null
    let data
    try {
      const currentReal = await realpath(record.realPath)
      if (!isContainedPath(currentReal, record.realRoot)) {
        entries.delete(key)
        throw notFoundError()
      }
      data = await readBoundedAsync(currentReal, maxBytes, signal)
    } catch (error) {
      if (signal?.aborted || error?.name === 'AbortError') throw error
      if (error?.code === 'ENOENT') throw error
      throw notFoundError()
    }
    if (!data) {
      entries.delete(key)
      throw notFoundError()
    }
    const actualId = `sha256:${createHash('sha256').update(data).digest('hex')}`
    if (actualId !== attachmentId) {
      entries.delete(key)
      throw notFoundError()
    }
    return { data, mediaType: record.mediaType, name: record.name }
  }

  return { promoteMessage, promoteMessages, lookup, readImage }
}
