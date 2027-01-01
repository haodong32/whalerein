import { createHash } from 'node:crypto'
import { constants } from 'node:fs'
import { open as openAsync, realpath } from 'node:fs/promises'
import { homedir } from 'node:os'
import { basename, extname, isAbsolute, join, relative, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const MAX_DEFAULT_ENTRIES = 256
const MAX_DEFAULT_IMAGE_BYTES = 20 * 1024 * 1024
const MAX_IMAGES_PER_MESSAGE = 16
const STREAM_CHUNK_BYTES = 64 * 1024
// Bounded prefix inspected for intrinsic dimensions while the whole file streams
// through SHA-256. Large JPEG EXIF/ICC metadata can push SOF past 64 KiB; files
// whose SOF/HEIF metadata lies beyond this window promote without dimensions.
const INSPECT_HEADER_BYTES = 512 * 1024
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
  '.avif',
])

const HEIC_BRANDS = new Set(['heic', 'heix', 'hevc', 'hevx', 'mif1', 'msf1'])
const AVIF_BRANDS = new Set(['avif', 'avis'])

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
    if (AVIF_BRANDS.has(brand)) return 'image/avif'
    // Generic HEIF major brands (`mif1`/`msf1`) are also used by AVIF files
    // that list `avif` in their compatible-brands list.
    if (brand === 'mif1' || brand === 'msf1') {
      const ftypSize = header.readUInt32BE(0)
      const limit = ftypSize >= 16 ? Math.min(ftypSize, header.length) : Math.min(16, header.length)
      for (let offset = 16; offset + 4 <= limit; offset += 4) {
        const compatible = header.toString('latin1', offset, offset + 4)
        if (AVIF_BRANDS.has(compatible)) return 'image/avif'
      }
    }
    if (HEIC_BRANDS.has(brand)) return 'image/heic'
  }
  return null
}

const MAX_RASTER_DIMENSION = 0x7fffffff

function normalizeRasterDimensions(width, height) {
  if (!Number.isInteger(width) || !Number.isInteger(height)) return null
  if (width <= 0 || height <= 0 || width > MAX_RASTER_DIMENSION || height > MAX_RASTER_DIMENSION) return null
  return { width, height }
}

function readPngDimensions(header) {
  if (header.length < 24) return null
  if (header.toString('latin1', 12, 16) !== 'IHDR') return null
  return normalizeRasterDimensions(header.readUInt32BE(16), header.readUInt32BE(20))
}

function readGifDimensions(header) {
  if (header.length < 10) return null
  return normalizeRasterDimensions(header.readUInt16LE(6), header.readUInt16LE(8))
}

const JPEG_SOF_MARKERS = new Set([
  0xc0, 0xc1, 0xc2, 0xc3, 0xc5, 0xc6, 0xc7, 0xc9, 0xca, 0xcb, 0xcd, 0xce, 0xcf,
])

/**
 * Walks JPEG marker segments (skipping APPn/COM/DQT and other payloads by their
 * declared length) until the first SOF carries the frame dimensions.
 */
function readJpegDimensions(header) {
  let offset = 2
  while (offset + 4 <= header.length) {
    if (header[offset] !== 0xff) return null
    let markerOffset = offset + 1
    while (markerOffset < header.length && header[markerOffset] === 0xff) markerOffset += 1
    if (markerOffset >= header.length) return null
    const marker = header[markerOffset]
    // EOI or start-of-scan before any SOF: no dimensions to read.
    if (marker === 0xd9 || marker === 0xda) return null
    if (marker === 0x01 || (marker >= 0xd0 && marker <= 0xd8)) {
      offset = markerOffset + 1
      continue
    }
    if (markerOffset + 3 > header.length) return null
    const segmentLength = header.readUInt16BE(markerOffset + 1)
    if (segmentLength < 2) return null
    if (JPEG_SOF_MARKERS.has(marker)) {
      if (markerOffset + 8 > header.length) return null
      const height = header.readUInt16BE(markerOffset + 4)
      const width = header.readUInt16BE(markerOffset + 6)
      return normalizeRasterDimensions(width, height)
    }
    offset = markerOffset + 1 + segmentLength
  }
  return null
}

function readWebpDimensions(header) {
  const fourcc = header.toString('latin1', 12, 16)
  if (fourcc === 'VP8X') {
    if (header.length < 30 || header.readUInt32LE(16) < 10) return null
    const width = 1 + (header[24] | (header[25] << 8) | (header[26] << 16))
    const height = 1 + (header[27] | (header[28] << 8) | (header[29] << 16))
    return normalizeRasterDimensions(width, height)
  }
  if (fourcc === 'VP8 ') {
    if (header.length < 30 || header.readUInt32LE(16) < 10) return null
    // Key-frame flag is bit 0 of the frame tag; then the 9d 01 2a start code.
    if (
      (header[20] & 1) !== 0 || header[23] !== 0x9d || header[24] !== 0x01 || header[25] !== 0x2a
    ) {
      return null
    }
    return normalizeRasterDimensions(header.readUInt16LE(26) & 0x3fff, header.readUInt16LE(28) & 0x3fff)
  }
  if (fourcc === 'VP8L') {
    if (header.length < 25 || header.readUInt32LE(16) < 5 || header[20] !== 0x2f) return null
    const bits = header.readUInt32LE(21)
    // Bits 29-31 are the version; bit 28 is alpha_is_used and must not reject.
    if ((bits >>> 29) !== 0) return null
    return normalizeRasterDimensions((bits & 0x3fff) + 1, ((bits >>> 14) & 0x3fff) + 1)
  }
  return null
}

function readIsoBox(buffer, offset, limit) {
  if (offset + 8 > limit) return null
  const size32 = buffer.readUInt32BE(offset)
  const type = buffer.toString('latin1', offset + 4, offset + 8)
  let headerSize = 8
  let size = size32
  if (size32 === 1) {
    if (offset + 16 > limit) return null
    const large = buffer.readBigUInt64BE(offset + 8)
    if (large > BigInt(Number.MAX_SAFE_INTEGER)) return null
    size = Number(large)
    headerSize = 16
  } else if (size32 === 0) {
    size = limit - offset
  }
  if (size < headerSize) return null
  const declaredEnd = offset + size
  return {
    type,
    start: offset,
    headerSize,
    end: Math.min(declaredEnd, limit),
    complete: declaredEnd <= limit,
  }
}

function findIsoBox(buffer, start, end, wantedType) {
  let offset = start
  while (offset + 8 <= end) {
    const box = readIsoBox(buffer, offset, end)
    if (!box) return null
    if (box.type === wantedType) return box
    if (!box.complete) return null
    offset = box.end
  }
  return null
}

function readIsoPitm(buffer, box) {
  const payload = box.start + box.headerSize
  if (payload + 4 > box.end) return null
  if (buffer[payload] === 0) {
    if (payload + 6 > box.end) return null
    return buffer.readUInt16BE(payload + 4)
  }
  if (payload + 8 > box.end) return null
  return buffer.readUInt32BE(payload + 4)
}

function readIsoIspe(buffer, box) {
  const payload = box.start + box.headerSize
  if (payload + 12 > box.end) return null
  return normalizeRasterDimensions(buffer.readUInt32BE(payload + 4), buffer.readUInt32BE(payload + 8))
}

function readIsoIrot(buffer, box) {
  const payload = box.start + box.headerSize
  if (payload + 1 > box.end) return null
  const angle = buffer[payload]
  return angle <= 3 ? angle : null
}

function readIsoClap(buffer, box) {
  const payload = box.start + box.headerSize
  if (payload + 32 > box.end) return null
  const widthN = buffer.readInt32BE(payload)
  const widthD = buffer.readInt32BE(payload + 4)
  const heightN = buffer.readInt32BE(payload + 8)
  const heightD = buffer.readInt32BE(payload + 12)
  if (widthN <= 0 || widthD <= 0 || heightN <= 0 || heightD <= 0) return null
  return { widthN, widthD, heightN, heightD }
}

function collectIsoIprp(buffer, iprp, properties, ipmaBoxes) {
  let offset = iprp.start + iprp.headerSize
  while (offset + 8 <= iprp.end) {
    const box = readIsoBox(buffer, offset, iprp.end)
    if (!box) return
    if (box.type === 'ipco') {
      let propOffset = box.start + box.headerSize
      while (propOffset + 8 <= box.end) {
        const property = readIsoBox(buffer, propOffset, box.end)
        if (!property) break
        properties.push(property)
        if (!property.complete) break
        propOffset = property.end
      }
    } else if (box.type === 'ipma') {
      ipmaBoxes.push(box)
    }
    if (!box.complete) break
    offset = box.end
  }
}

function readIsoIpmaAssociations(buffer, box, primaryItemId) {
  const payload = box.start + box.headerSize
  if (payload + 8 > box.end) return null
  const version = buffer[payload]
  const flags = buffer.readUInt32BE(payload) & 0xffffff
  let offset = payload + 4
  const entryCount = buffer.readUInt32BE(offset)
  offset += 4
  const wideItem = version >= 1
  const wideAssociation = (flags & 1) === 1
  const itemBytes = wideItem ? 4 : 2
  const associationBytes = wideAssociation ? 2 : 1
  const indexes = []
  for (let entry = 0; entry < entryCount; entry += 1) {
    if (offset + itemBytes + 1 > box.end) return null
    const itemId = wideItem ? buffer.readUInt32BE(offset) : buffer.readUInt16BE(offset)
    offset += itemBytes
    const count = buffer[offset]
    offset += 1
    if (offset + count * associationBytes > box.end) return null
    for (let index = 0; index < count; index += 1) {
      const raw = wideAssociation ? buffer.readUInt16BE(offset) : buffer[offset]
      offset += associationBytes
      const propertyIndex = raw & (wideAssociation ? 0x7fff : 0x7f)
      if (itemId === primaryItemId && propertyIndex > 0) indexes.push(propertyIndex)
    }
  }
  return indexes
}

/**
 * Resolves the primary item's `ispe` property through `meta/pitm`, `iprp/ipco`
 * and `iprp/ipma`, then applies its associated clean aperture (`clap`) and
 * rotation (`irot`) so HEIC/AVIF report displayed intrinsic dimensions.
 */
function readIsoMetaDimensions(header) {
  const meta = findIsoBox(header, 0, header.length, 'meta')
  if (!meta) return null
  let offset = meta.start + meta.headerSize + 4
  if (offset > meta.end) return null
  let primaryItemId = null
  const properties = []
  const ipmaBoxes = []
  while (offset + 8 <= meta.end) {
    const box = readIsoBox(header, offset, meta.end)
    if (!box) break
    if (box.type === 'pitm') {
      const id = readIsoPitm(header, box)
      if (id !== null) primaryItemId = id
    } else if (box.type === 'iprp') {
      collectIsoIprp(header, box, properties, ipmaBoxes)
    }
    if (!box.complete) break
    offset = box.end
  }
  if (primaryItemId === null || properties.length === 0 || ipmaBoxes.length === 0) return null
  const associatedIndexes = []
  for (const ipma of ipmaBoxes) {
    const indexes = readIsoIpmaAssociations(header, ipma, primaryItemId)
    if (!indexes) return null
    associatedIndexes.push(...indexes)
  }
  let dimensions = null
  let cleanAperture = null
  let rotation = 0
  for (const propertyIndex of associatedIndexes) {
    const property = properties[propertyIndex - 1]
    if (!property) continue
    if (property.type === 'ispe' && !dimensions) {
      dimensions = readIsoIspe(header, property)
    } else if (property.type === 'clap' && !cleanAperture) {
      cleanAperture = readIsoClap(header, property)
      if (!cleanAperture) return null
    } else if (property.type === 'irot') {
      const angle = readIsoIrot(header, property)
      if (angle === null) return null
      rotation = angle
    }
  }
  if (!dimensions) return null
  let { width, height } = dimensions
  if (cleanAperture) {
    const croppedWidth = cleanAperture.widthN / cleanAperture.widthD
    const croppedHeight = cleanAperture.heightN / cleanAperture.heightD
    if (
      !Number.isInteger(croppedWidth) || !Number.isInteger(croppedHeight) ||
      croppedWidth <= 0 || croppedHeight <= 0 || croppedWidth > width || croppedHeight > height
    ) {
      return null
    }
    width = croppedWidth
    height = croppedHeight
  }
  if (rotation % 2 === 1) [width, height] = [height, width]
  return normalizeRasterDimensions(width, height)
}

function extractRasterDimensions(header, mediaType) {
  switch (mediaType) {
    case 'image/png':
      return readPngDimensions(header)
    case 'image/gif':
      return readGifDimensions(header)
    case 'image/jpeg':
      return readJpegDimensions(header)
    case 'image/webp':
      return readWebpDimensions(header)
    case 'image/heic':
    case 'image/avif':
      return readIsoMetaDimensions(header)
    default:
      return null
  }
}

const TABLE_SEPARATOR = /^\s*\|?\s*:?-{3,}:?\s*(?:\|\s*:?-{3,}:?\s*)+\|?\s*$/
const STANDALONE_HTML_IMG = /^<img\b([^>]*?)\/?>$/i
const HTML_IMG_ATTR = /\b(src|alt)\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'=<>`]+))/gi

function isTableRow(line, nextLine = '') {
  const trimmed = line.trim()
  if (!trimmed) return false
  if (trimmed.startsWith('|') && trimmed.indexOf('|', 1) > 0) return true
  if (TABLE_SEPARATOR.test(trimmed)) return true
  if (trimmed.includes('|') && TABLE_SEPARATOR.test(nextLine.trim())) return true
  return false
}

function parseHtmlImgAttrs(attrText) {
  let src = ''
  let alt = ''
  HTML_IMG_ATTR.lastIndex = 0
  let match
  while ((match = HTML_IMG_ATTR.exec(attrText)) !== null) {
    const key = match[1].toLowerCase()
    const val = match[2] ?? match[3] ?? match[4] ?? ''
    if (key === 'src') src = val.trim()
    else if (key === 'alt') alt = val.trim()
  }
  return src ? { alt, rawDest: src } : null
}

/**
 * Extracts inline Markdown (`![alt](dest)`) and HTML (`<img src="...">`) image
 * references from a single line, skipping inline backtick code spans so
 * documentation examples are untouched.
 */
function extractInlineImages(line) {
  const results = []
  let i = 0
  while (i < line.length) {
    // Skip inline code spans delimited by N backticks.
    if (line[i] === '`') {
      let ticks = 0
      while (i + ticks < line.length && line[i + ticks] === '`') ticks += 1
      const delim = '`'.repeat(ticks)
      const close = line.indexOf(delim, i + ticks)
      if (close !== -1) {
        i = close + ticks
        continue
      }
      i += ticks
      continue
    }
    if (line[i] === '\\' && i + 1 < line.length) {
      i += 2
      continue
    }
    if (line[i] === '<' && /^<img\b/i.test(line.slice(i, i + 6))) {
      const endTag = line.indexOf('>', i + 4)
      if (endTag !== -1) {
        const parsed = parseHtmlImgAttrs(line.slice(i + 4, endTag))
        if (parsed) results.push(parsed)
        i = endTag + 1
        continue
      }
    }
    if (line[i] === '!' && line[i + 1] === '[') {
      let depth = 0
      let closeBracket = -1
      for (let j = i + 1; j < line.length; j += 1) {
        const ch = line[j]
        if (ch === '\\' && j + 1 < line.length) {
          j += 1
          continue
        }
        if (ch === '[') depth += 1
        else if (ch === ']') {
          depth -= 1
          if (depth === 0) {
            closeBracket = j
            break
          }
        }
      }
      if (closeBracket !== -1 && line[closeBracket + 1] === '(') {
        const destStart = closeBracket + 2
        let closeParen = -1
        if (line[destStart] === '<') {
          const angleEnd = line.indexOf('>', destStart + 1)
          if (angleEnd !== -1) {
            const afterAngle = line.indexOf(')', angleEnd + 1)
            if (afterAngle !== -1) closeParen = afterAngle
          }
        } else {
          let parenDepth = 0
          for (let k = destStart; k < line.length; k += 1) {
            const ch = line[k]
            if (ch === '\\' && k + 1 < line.length) {
              k += 1
              continue
            }
            if (ch === '(') parenDepth += 1
            else if (ch === ')') {
              if (parenDepth === 0) {
                closeParen = k
                break
              }
              parenDepth -= 1
            }
          }
        }
        if (closeParen !== -1) {
          const alt = line.slice(i + 2, closeBracket)
          const rawDest = line.slice(destStart, closeParen).trim()
          if (rawDest) results.push({ alt, rawDest })
          i = closeParen + 1
          continue
        }
      }
    }
    i += 1
  }
  return results
}

function parseStandaloneImageLine(line) {
  const trimmed = line.trim()
  const htmlMatch = STANDALONE_HTML_IMG.exec(trimmed)
  if (htmlMatch) return parseHtmlImgAttrs(htmlMatch[1])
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
  if (decoded.startsWith('~/')) {
    const home = homedir()
    if (!home) return null
    return { path: join(home, decoded.slice(2)), isExplicitAbsolute: true }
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
    const header = Buffer.allocUnsafe(Math.min(INSPECT_HEADER_BYTES, info.size))
    let headerBytes = 0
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
      if (headerBytes < header.length) {
        const copyBytes = Math.min(bytesRead, header.length - headerBytes)
        chunk.copy(header, headerBytes, 0, copyBytes)
        headerBytes += copyBytes
      }
      total += bytesRead
      if (total > maxBytes) return null
      hash.update(chunk.subarray(0, bytesRead))
    }

    if (total === 0 || total !== info.size || !mediaType) return null
    const dimensions = extractRasterDimensions(header.subarray(0, headerBytes), mediaType)
    return {
      attachmentId: `sha256:${hash.digest('hex')}`,
      mediaType,
      size: info.size,
      mtimeMs: info.mtimeMs,
      width: dimensions?.width,
      height: dimensions?.height,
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

function expandTabs(line) {
  if (!line.includes('\t')) return line
  let expanded = ''
  let column = 0
  for (const ch of line) {
    if (ch === '\t') {
      const spaces = 4 - (column % 4)
      expanded += ' '.repeat(spaces)
      column += spaces
    } else {
      expanded += ch
      column += 1
    }
  }
  return expanded
}

function isBlankFrom(line, pos) {
  for (let i = pos; i < line.length; i += 1) {
    if (line[i] !== ' ') return false
  }
  return true
}

function matchBlockquoteMarker(line, pos) {
  let i = pos
  let spaces = 0
  while (i < line.length && line[i] === ' ' && spaces < 3) {
    i += 1
    spaces += 1
  }
  if (line[i] !== '>') return -1
  i += 1
  if (line[i] === ' ') i += 1
  return i
}

function matchFenceOpen(line, pos) {
  let i = pos
  let indent = 0
  while (i < line.length && line[i] === ' ' && indent < 4) {
    i += 1
    indent += 1
  }
  if (indent > 3) return null
  const ch = line[i]
  if (ch !== '`' && ch !== '~') return null
  let run = 0
  while (i + run < line.length && line[i + run] === ch) run += 1
  if (run < 3) return null
  const info = line.slice(i + run)
  if (ch === '`' && info.includes('`')) return null
  return { char: ch, length: run }
}

function matchFenceClose(line, pos, char, length) {
  let i = pos
  let indent = 0
  while (i < line.length && line[i] === ' ' && indent < 4) {
    i += 1
    indent += 1
  }
  if (indent > 3) return false
  let run = 0
  while (i + run < line.length && line[i + run] === char) run += 1
  if (run < length) return false
  let trailing = i + run
  while (trailing < line.length && line[trailing] === ' ') trailing += 1
  return trailing === line.length
}

function isAtxHeading(line, pos) {
  let i = pos
  let indent = 0
  while (i < line.length && line[i] === ' ' && indent < 4) {
    i += 1
    indent += 1
  }
  if (indent > 3) return false
  let hashes = 0
  while (i + hashes < line.length && line[i + hashes] === '#') hashes += 1
  if (hashes < 1 || hashes > 6) return false
  return i + hashes === line.length || line[i + hashes] === ' '
}

function isThematicBreak(line, pos) {
  let i = pos
  let indent = 0
  while (i < line.length && line[i] === ' ' && indent < 4) {
    i += 1
    indent += 1
  }
  if (indent > 3) return false
  const ch = line[i]
  if (ch !== '*' && ch !== '-' && ch !== '_') return false
  let count = 0
  for (; i < line.length; i += 1) {
    if (line[i] === ch) count += 1
    else if (line[i] !== ' ') return false
  }
  return count >= 3
}

function isSetextUnderline(line, pos) {
  let i = pos
  let indent = 0
  while (i < line.length && line[i] === ' ' && indent < 4) {
    i += 1
    indent += 1
  }
  if (indent > 3) return false
  const ch = line[i]
  if (ch !== '=' && ch !== '-') return false
  let count = 0
  while (i < line.length && line[i] === ch) {
    i += 1
    count += 1
  }
  if (count < 1) return false
  while (i < line.length && line[i] === ' ') i += 1
  return i === line.length
}

/**
 * Parses a CommonMark list marker at `pos`. Returns the item's content padding
 * relative to its parent container's content start (`pos`), so list matching
 * stays correct when a parent blockquote's marker width shifts between lines.
 * An ordered list can only interrupt a paragraph when it starts at 1.
 */
function parseListMarker(line, pos, interruptingParagraph) {
  let i = pos
  let lead = 0
  while (i < line.length && line[i] === ' ' && lead < 3) {
    i += 1
    lead += 1
  }
  if (i >= line.length) return null
  let markerWidth = 1
  const ch = line[i]
  if (ch === '-' || ch === '+' || ch === '*') {
    markerWidth = 1
  } else if (ch >= '0' && ch <= '9') {
    let digitsEnd = i
    while (digitsEnd < line.length && line[digitsEnd] >= '0' && line[digitsEnd] <= '9' && digitsEnd - i < 9) {
      digitsEnd += 1
    }
    const delimiter = line[digitsEnd]
    if (delimiter !== '.' && delimiter !== ')') return null
    if (interruptingParagraph && Number(line.slice(i, digitsEnd)) !== 1) return null
    markerWidth = digitsEnd - i + 1
  } else {
    return null
  }
  const afterMarker = i + markerWidth
  if (afterMarker < line.length && line[afterMarker] !== ' ') return null
  let spaces = 0
  let cursor = afterMarker
  while (cursor < line.length && line[cursor] === ' ') {
    spaces += 1
    cursor += 1
  }
  if (cursor >= line.length) {
    return { padding: lead + markerWidth + 1, blank: true }
  }
  if (spaces === 0) return null
  const markerSpaces = spaces > 4 ? 1 : spaces
  return { padding: lead + markerWidth + markerSpaces, blank: false }
}

function startsParagraphInterruptingBlock(line, pos) {
  if (matchBlockquoteMarker(line, pos) !== -1) return true
  if (matchFenceOpen(line, pos)) return true
  if (isAtxHeading(line, pos) || isThematicBreak(line, pos)) return true
  return parseListMarker(line, pos, true) !== null
}

/**
 * Tracks the CommonMark block context needed to tell literal code blocks from
 * prose: blockquotes (including nested/quoted fences), list item indentation,
 * paragraphs (indented code cannot interrupt them), fenced and indented code.
 * A `true` result means the line is literal code and must not be scanned for
 * image references; when the context is ambiguous the line stays prose so a
 * real image still renders rather than being silently skipped.
 */
export const MAX_TRACKED_CONTAINERS = 64

export function createMarkdownBlockTracker() {
  const containers = []
  const stats = { containerVisits: 0 }
  let leaf = null
  return {
    stats,
    consume(rawLine) {
      // CRLF input keeps `\r` on every line when the caller splits on `\n`;
      // block structure must not see it as content.
      const normalized = rawLine.endsWith('\r') ? rawLine.slice(0, -1) : rawLine
      const line = expandTabs(normalized)
      let pos = 0
      let matched = 0
      for (; matched < containers.length; matched += 1) {
        stats.containerVisits += 1
        const container = containers[matched]
        if (container.type === 'blockquote') {
          const next = matchBlockquoteMarker(line, pos)
          if (next === -1) break
          pos = next
          continue
        }
        // A list item stays open across blank lines inside it; non-blank
        // continuation requires indentation to the item's relative padding.
        if (isBlankFrom(line, pos)) continue
        const target = pos + container.padding
        let cursor = pos
        while (cursor < target && cursor < line.length && line[cursor] === ' ') cursor += 1
        if (cursor !== target) break
        pos = cursor
      }
      if (matched < containers.length) {
        const blankAtMatched = isBlankFrom(line, pos)
        // A paragraph may lazily continue without its container prefixes.
        if (
          leaf && leaf.type === 'paragraph' && !blankAtMatched &&
          !startsParagraphInterruptingBlock(line, pos)
        ) {
          return false
        }
        containers.length = matched
        leaf = null
      }
      // Blankness is measured after container markers are consumed: `>` and
      // `> ` are blank lines inside a blockquote.
      const blank = isBlankFrom(line, pos)
      while (true) {
        if (leaf && leaf.type === 'fenced') {
          if (matchFenceClose(line, pos, leaf.char, leaf.length)) leaf = null
          return true
        }
        if (leaf && leaf.type === 'indented') {
          if (blank) return true
          let indent = 0
          while (pos + indent < line.length && line[pos + indent] === ' ' && indent < 4) indent += 1
          if (indent >= 4) return true
          leaf = null
          continue
        }
        if (leaf && leaf.type === 'paragraph') {
          if (blank) {
            leaf = null
            return false
          }
          if (isSetextUnderline(line, pos)) {
            leaf = null
            return false
          }
          if (!startsParagraphInterruptingBlock(line, pos)) return false
          leaf = null
        }
        if (isBlankFrom(line, pos)) return false
        const blockquoteNext = matchBlockquoteMarker(line, pos)
        if (blockquoteNext !== -1) {
          if (containers.length >= MAX_TRACKED_CONTAINERS) {
            leaf = { type: 'paragraph' }
            return false
          }
          containers.push({ type: 'blockquote' })
          pos = blockquoteNext
          continue
        }
        let indent = 0
        while (pos + indent < line.length && line[pos + indent] === ' ' && indent < 4) indent += 1
        if (indent >= 4) {
          leaf = { type: 'indented' }
          return true
        }
        const fence = matchFenceOpen(line, pos)
        if (fence) {
          leaf = { type: 'fenced', char: fence.char, length: fence.length }
          return true
        }
        if (isAtxHeading(line, pos) || isThematicBreak(line, pos)) return false
        const listItem = parseListMarker(line, pos, false)
        if (listItem) {
          if (containers.length >= MAX_TRACKED_CONTAINERS) {
            leaf = { type: 'paragraph' }
            return false
          }
          containers.push({ type: 'listItem', padding: listItem.padding })
          pos += listItem.padding
          if (listItem.blank || pos >= line.length) return false
          continue
        }
        leaf = { type: 'paragraph' }
        return false
      }
    },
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
  /** @type {Map<string, { mtimeMs: number, size: number, mediaType: string, attachmentId: string, width?: number, height?: number }>} */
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
    let width
    let height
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
        width = cached.width
        height = cached.height
        rememberDigest(realTarget, cached)
      } else {
        const probed = await probeAndHashRasterImage(realTarget, maxBytes, signal)
        if (!probed) return null
        attachmentId = probed.attachmentId
        mediaType = probed.mediaType
        size = probed.size
        width = probed.width
        height = probed.height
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

    const native = {
      attachment_id: attachmentId,
      media_type: mediaType,
    }
    if (width !== undefined && height !== undefined) {
      native.width = width
      native.height = height
    }
    native.bytes = size
    native.name = fallbackName

    return {
      type: 'attachment',
      media_type: mediaType,
      name,
      size,
      available: true,
      native,
    }
  }

  async function splitTextBlock(text, sessionId, workspaceRoot, budget, signal) {
    if (typeof text !== 'string' || (!text.includes('![') && !/<img\b/i.test(text))) return null
    const lines = text.split('\n')
    const blocks = []
    let buffer = []
    let pendingTableAttachments = []
    let inTable = false
    let promoted = false
    const blockTracker = createMarkdownBlockTracker()

    const flushBuffer = () => {
      const joined = buffer.join('\n').trim()
      buffer = []
      if (joined.length > 0) blocks.push({ type: 'text', text: joined })
    }

    const flushTableAttachments = () => {
      if (pendingTableAttachments.length === 0) return
      flushBuffer()
      blocks.push(...pendingTableAttachments)
      pendingTableAttachments = []
    }

    const consumeAttachment = (attachment, removedBytes = 0) => {
      const addedBytes = Buffer.byteLength(JSON.stringify(attachment)) - removedBytes
      if (budget.remainingBytes !== null && addedBytes > budget.remainingBytes) return false
      promoted = true
      budget.remainingCount -= 1
      if (budget.remainingBytes !== null && addedBytes > 0) {
        budget.remainingBytes -= addedBytes
      }
      return true
    }

    for (let idx = 0; idx < lines.length; idx += 1) {
      const line = lines[idx]
      const nextLine = idx + 1 < lines.length ? lines[idx + 1] : ''
      if (blockTracker.consume(line)) {
        if (inTable) {
          inTable = false
          flushTableAttachments()
        }
        buffer.push(line)
        continue
      }

      const tableRow = isTableRow(line, nextLine) || (inTable && line.includes('|'))
      if (inTable && !tableRow) {
        inTable = false
        flushTableAttachments()
      }
      if (tableRow) inTable = true

      const standalone = !tableRow ? parseStandaloneImageLine(line) : null
      if (standalone && budget.remainingCount > 0) {
        const attachment = await resolveAndRegister(
          sessionId,
          workspaceRoot,
          standalone.rawDest,
          standalone.alt,
          signal,
        )
        if (attachment && consumeAttachment(attachment, Buffer.byteLength(line))) {
          flushBuffer()
          blocks.push(attachment)
          continue
        }
      }

      buffer.push(line)

      if (!standalone && budget.remainingCount > 0 && (line.includes('![') || /<img\b/i.test(line))) {
        const inlineImages = extractInlineImages(line)
        const emitted = []
        for (const img of inlineImages) {
          if (budget.remainingCount <= 0) break
          const attachment = await resolveAndRegister(
            sessionId,
            workspaceRoot,
            img.rawDest,
            img.alt,
            signal,
          )
          if (attachment && consumeAttachment(attachment, 0)) {
            emitted.push(attachment)
          }
        }
        if (emitted.length > 0) {
          if (tableRow) {
            pendingTableAttachments.push(...emitted)
          } else {
            flushBuffer()
            blocks.push(...emitted)
          }
        }
      }
    }

    if (!promoted) return null
    flushBuffer()
    if (pendingTableAttachments.length > 0) {
      blocks.push(...pendingTableAttachments)
    }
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
