import { createHash } from 'node:crypto'
import { readFileSync, realpathSync, statSync } from 'node:fs'
import { readFile, realpath, stat } from 'node:fs/promises'
import { basename, extname, isAbsolute, resolve, sep } from 'node:path'
import { fileURLToPath } from 'node:url'

const MAX_DEFAULT_ENTRIES = 256
const MAX_DEFAULT_IMAGE_BYTES = 20 * 1024 * 1024

const IMAGE_MEDIA_TYPES = new Map([
  ['.png', 'image/png'],
  ['.jpg', 'image/jpeg'],
  ['.jpeg', 'image/jpeg'],
  ['.webp', 'image/webp'],
  ['.gif', 'image/gif'],
  ['.heic', 'image/heic'],
])

const STANDALONE_IMAGE_LINE = /^\s*!\[([^\]]*)\]\(([^)\r\n]+)\)\s*$/
const FENCE_LINE = /^\s*(?:`{3,}|~{3,})/

function parseMarkdownImageTarget(rawTarget) {
  let target = rawTarget.trim()
  if (target.startsWith('<') && target.endsWith('>')) {
    target = target.slice(1, -1).trim()
  } else {
    // Strip optional Markdown title: ![alt](/path.png "title")
    const titleMatch = target.match(/^(\S+)\s+(?:"[^"]*"|'[^']*'|\([^)]*\))$/)
    if (titleMatch) target = titleMatch[1]
  }
  if (!target) return null
  if (/^(?:https?|data|mailto):/i.test(target)) return null
  if (/^file:/i.test(target)) {
    try {
      return fileURLToPath(target)
    } catch {
      return null
    }
  }
  return target
}

function isContainedPath(realTarget, realRoot) {
  if (realTarget === realRoot) return false
  const prefix = realRoot.endsWith(sep) ? realRoot : `${realRoot}${sep}`
  return realTarget.startsWith(prefix)
}

function mediaTypeForPath(filePath) {
  return IMAGE_MEDIA_TYPES.get(extname(filePath).toLowerCase()) ?? null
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

  function resolveAndRegister(sessionId, workspaceRoot, rawTarget, altText) {
    if (typeof sessionId !== 'string' || !sessionId) return null
    if (typeof workspaceRoot !== 'string' || !workspaceRoot) return null
    const parsedPath = parseMarkdownImageTarget(rawTarget)
    if (!parsedPath) return null

    let realRoot
    let realTarget
    let info
    try {
      realRoot = realpathSync(workspaceRoot)
      const candidate = isAbsolute(parsedPath) ? parsedPath : resolve(realRoot, parsedPath)
      realTarget = realpathSync(candidate)
      if (!isContainedPath(realTarget, realRoot)) return null
      info = statSync(realTarget)
    } catch {
      return null
    }
    if (!info.isFile() || info.size <= 0 || info.size > maxBytes) return null
    const mediaType = mediaTypeForPath(realTarget)
    if (!mediaType) return null

    let attachmentId
    const cached = digestCache.get(realTarget)
    if (cached && cached.mtimeMs === info.mtimeMs && cached.size === info.size) {
      attachmentId = cached.attachmentId
    } else {
      let bytes
      try {
        bytes = Buffer.from(
          // Synchronous read is bounded by `maxBytes` and cached by (path, mtime, size).
          // Using a dynamic import-free sync read via node:fs keeps promotion pure inside
          // synchronous history/watch projection.
          readFileSyncBounded(realTarget),
        )
      } catch {
        return null
      }
      if (bytes.length !== info.size) return null
      attachmentId = `sha256:${createHash('sha256').update(bytes).digest('hex')}`
      if (digestCache.size >= maxEntries) {
        const oldest = digestCache.keys().next().value
        if (oldest !== undefined) digestCache.delete(oldest)
      }
      digestCache.set(realTarget, { mtimeMs: info.mtimeMs, size: info.size, attachmentId })
    }

    const fallbackName = basename(realTarget)
    const trimmedAlt = typeof altText === 'string' ? altText.trim() : ''
    const name = (trimmedAlt || fallbackName).slice(0, 128)
    const key = `${sessionId}\0${attachmentId}`
    remember(key, {
      realPath: realTarget,
      realRoot,
      mediaType,
      bytes: info.size,
      name: fallbackName,
    })

    return {
      type: 'attachment',
      media_type: mediaType,
      name,
      size: info.size,
      available: true,
      native: {
        attachment_id: attachmentId,
        media_type: mediaType,
        bytes: info.size,
        name: fallbackName,
      },
    }
  }

  function splitTextBlock(text, sessionId, workspaceRoot) {
    if (typeof text !== 'string' || !text.includes('![')) return null
    const lines = text.split('\n')
    const blocks = []
    let buffer = []
    let inFence = false
    let promoted = false

    const flushBuffer = () => {
      const joined = buffer.join('\n').trim()
      buffer = []
      if (joined.length > 0) blocks.push({ type: 'text', text: joined })
    }

    for (const line of lines) {
      if (FENCE_LINE.test(line)) {
        inFence = !inFence
        buffer.push(line)
        continue
      }
      if (!inFence) {
        const match = line.match(STANDALONE_IMAGE_LINE)
        if (match) {
          const attachment = resolveAndRegister(sessionId, workspaceRoot, match[2], match[1])
          if (attachment) {
            promoted = true
            flushBuffer()
            blocks.push(attachment)
            continue
          }
        }
      }
      buffer.push(line)
    }

    if (!promoted) return null
    flushBuffer()
    return blocks
  }

  function promoteMessage(message, sessionId, workspaceRoot) {
    if (!message || message.role !== 'assistant' || !workspaceRoot) return message
    if (!Array.isArray(message.blocks) || message.blocks.length === 0) return message
    let changed = false
    const nextBlocks = []
    for (const block of message.blocks) {
      if (block?.type === 'text' && typeof block.text === 'string') {
        const expanded = splitTextBlock(block.text, sessionId, workspaceRoot)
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

  function promoteMessages(messages, sessionId, workspaceRoot) {
    if (!Array.isArray(messages) || messages.length === 0 || !workspaceRoot) return messages
    let changed = false
    const next = messages.map(message => {
      const updated = promoteMessage(message, sessionId, workspaceRoot)
      if (updated !== message) changed = true
      return updated
    })
    return changed ? next : messages
  }

  function lookup(sessionId, attachmentId) {
    if (typeof sessionId !== 'string' || typeof attachmentId !== 'string') return null
    return entries.get(`${sessionId}\0${attachmentId}`) ?? null
  }

  async function readImage(sessionId, attachmentId, signal) {
    const record = lookup(sessionId, attachmentId)
    if (!record) return null
    const currentReal = await realpath(record.realPath)
    if (!isContainedPath(currentReal, record.realRoot)) {
      const error = new Error('attachment outside workspace')
      error.code = 'ENOENT'
      throw error
    }
    const info = await stat(currentReal)
    if (!info.isFile() || info.size <= 0 || info.size > maxBytes) {
      const error = new Error('attachment unavailable')
      error.code = 'ENOENT'
      throw error
    }
    signal?.throwIfAborted?.()
    const data = await readFile(currentReal, { signal })
    return { data, mediaType: record.mediaType, name: record.name }
  }

  return { promoteMessage, promoteMessages, lookup, readImage }
}

function readFileSyncBounded(filePath) {
  return readFileSync(filePath)
}
