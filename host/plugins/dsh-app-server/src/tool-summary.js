/**
 * Bounded, privacy-safe display summaries for tool arguments.
 *
 * Byte-faithful port of `whalerein_hub::util::summarize_tool_arguments`: the
 * returned string is display metadata only and must never be written to logs
 * or diagnostics. Raw tool arguments are never echoed beyond the allowlisted
 * key that produced the summary, and the summary is a single line bounded to
 * 120 characters.
 *
 * Zero dependencies so it stays usable from Node and Bun alike.
 */

const MAX_TOOL_SUMMARY_CHARS = 120

// Unicode `White_Space` (what Rust's `str::trim` uses). JavaScript's `\s`
// additionally includes U+FEFF, which is a format character in Unicode.
const WHITESPACE = /[\t\n\v\f\r \u0085\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]/
const CONTROL = /\p{Cc}/u

const isWhitespace = character => WHITESPACE.test(character)
const isControl = character => CONTROL.test(character)

function trimWhitespace(value) {
  let start = 0
  let end = value.length
  while (start < end && isWhitespace(value[start])) start += 1
  while (end > start && isWhitespace(value[end - 1])) end -= 1
  return value.slice(start, end)
}

const isBlank = value => trimWhitespace(value) === ''

/** Rust's `to_ascii_lowercase`, which never touches non-ASCII characters. */
function asciiLower(value) {
  let out = ''
  for (const character of value) {
    const code = character.charCodeAt(0)
    out += code >= 65 && code <= 90 ? String.fromCharCode(code + 32) : character
  }
  return out
}

function asString(value) {
  return typeof value === 'string' ? value : undefined
}

const hasOwn = (value, key) => value !== null && typeof value === 'object'
  && Object.hasOwn(value, key)

function allowlistedString(object, key) {
  if (!hasOwn(object, key)) return undefined
  return asString(object[key])
}

function firstNonBlankString(object, keys) {
  for (const key of keys) {
    const value = allowlistedString(object, key)
    if (value !== undefined && !isBlank(value)) return value
  }
  return undefined
}

/**
 * Candidate extraction. The category match runs against the trimmed lowercase
 * name, mirroring Rust's `match lower.as_str()`; the MCP/dynamic arms bind that
 * same lowercased value.
 */
function candidateFor(name, object) {
  const lower = asciiLower(trimWhitespace(name))
  switch (lower) {
    case 'bash':
    case 'command':
    case 'shell':
    case 'exec':
    case 'commandexecution': {
      const description = allowlistedString(object, 'description')
      if (description !== undefined && !isBlank(description)) return description
      return allowlistedString(object, 'command') ?? allowlistedString(object, 'cmd')
    }
    case 'read':
    case 'edit':
    case 'write':
    case 'patch':
    case 'view':
    case 'filechange':
      return allowlistedString(object, 'file_path') ?? allowlistedString(object, 'path')
    case 'grep':
    case 'glob':
    case 'search':
    case 'find':
    case 'websearch':
      return allowlistedString(object, 'pattern') ?? allowlistedString(object, 'query')
    default:
      if (lower === 'mcptoolcall' || lower.startsWith('mcp:')
        || lower === 'dynamictoolcall' || lower.startsWith('dynamic:')) {
        return firstNonBlankString(object, [
          'description', 'query', 'pattern', 'path', 'file_path', 'title', 'name',
        ])
      }
      return undefined
  }
}

function sanitizeSingleLineSummary(value) {
  let line
  for (const raw of value.split('\n')) {
    const trimmed = trimWhitespace(raw)
    if (trimmed !== '') {
      line = trimmed
      break
    }
  }
  if (line === undefined) return undefined
  let out = ''
  let truncated = false
  let index = 0
  for (const raw of line) {
    const character = isControl(raw) ? ' ' : raw
    if (index >= MAX_TOOL_SUMMARY_CHARS) {
      truncated = true
      break
    }
    out += character
    index += 1
  }
  const trimmed = trimWhitespace(out)
  if (trimmed === '') return undefined
  return truncated ? `${trimmed}…` : trimmed
}

/**
 * Extract a bounded, single-line display summary from raw tool arguments.
 *
 * `args` is the native `arguments`/`input` value: a JSON object, a JSON string
 * encoding an object, or anything else (unsupported → `undefined`).
 *
 * @param {string} name native tool name
 * @param {unknown} args native tool arguments
 * @returns {string|undefined}
 */
export function summarizeToolArguments(name, args) {
  if (args === null || args === undefined) return undefined
  let object
  if (typeof args === 'string') {
    let parsed
    try {
      parsed = JSON.parse(args)
    } catch {
      return undefined
    }
    if (parsed === null || typeof parsed !== 'object' || Array.isArray(parsed)) {
      return undefined
    }
    object = parsed
  } else if (typeof args === 'object' && !Array.isArray(args)) {
    object = args
  } else {
    return undefined
  }
  const candidate = candidateFor(name, object)
  if (candidate === undefined) return undefined
  return sanitizeSingleLineSummary(candidate)
}
