// Shared constants for the WhaleRein Hub thin bridge.
//
// The bridge protocol is private to Hub and this plugin. DSH's own version is
// reported for diagnostics only; compatibility is negotiated on this protocol
// plus the exact bridge version installed by Hub.

import manifest from '../package.json' with { type: 'json' }

export const BRIDGE_PROTOCOL = manifest.whalereinBridgeProtocol
export const BRIDGE_VERSION = manifest.version
export const BRIDGE_HMAC_DOMAIN = 'whalerein-hub/dsh-bridge/v1'
export const MAX_FRAME_BYTES = 256 * 1024
export const DEFAULT_APPROVAL_TTL_MS = 5 * 60 * 1000
export const RECENT_RECEIPT_LIMIT = 64

/** Operations the live plugin can prove inside this DSH composition. */
export function detectFeatures(ctx) {
  const features = []
  if (ctx?.get?.('sessionController')) {
    features.push(
      'session_list',
      'session_events',
      'session_state',
      'session_follow',
      'session_prompt',
      'session_cancel',
      'session_fork',
      'session_model_catalog',
      'session_select_model',
      'session_update_queue',
      'session_wait',
    )
  }
  if (ctx?.get?.('userQuestions')) features.push('question_answer')
  if (ctx?.get?.('approval')) features.push('approval_waterfall')
  if (ctx?.get?.('attachments')) features.push('attachments')
  return features
}
// The bridge is compiled against the DSH 0.2.2-rc.1 Web/connection surface.
// A profile below this line lacks APIs the bridge requires (authenticated web
// peer, attachment reads), so startup fails with an explicit error instead of
// half-working until the first user action.
export const MIN_DSH_VERSION = '0.2.2-rc.1'

function parseVersion(value) {
  if (typeof value !== 'string') return null
  const match = /^v?(\d+)\.(\d+)\.(\d+)(?:-([0-9A-Za-z.-]+))?(?:\+[0-9A-Za-z.-]+)?$/.exec(value.trim())
  if (match === null) return null
  return {
    numbers: [Number(match[1]), Number(match[2]), Number(match[3])],
    prerelease: match[4] === undefined ? [] : match[4].split('.'),
  }
}

function compareIdentifier(left, right) {
  const leftNumeric = /^\d+$/.test(left)
  const rightNumeric = /^\d+$/.test(right)
  if (leftNumeric && rightNumeric) return Number(left) - Number(right)
  if (leftNumeric) return -1
  if (rightNumeric) return 1
  return left < right ? -1 : left > right ? 1 : 0
}

/** Semver ordering sufficient for the DSH version gate. */
export function compareDshVersions(left, right) {
  const a = parseVersion(left)
  const b = parseVersion(right)
  if (a === null || b === null) return null
  for (let index = 0; index < 3; index += 1) {
    if (a.numbers[index] !== b.numbers[index]) return a.numbers[index] - b.numbers[index]
  }
  if (a.prerelease.length === 0 && b.prerelease.length === 0) return 0
  if (a.prerelease.length === 0) return 1
  if (b.prerelease.length === 0) return -1
  const length = Math.max(a.prerelease.length, b.prerelease.length)
  for (let index = 0; index < length; index += 1) {
    if (a.prerelease[index] === undefined) return -1
    if (b.prerelease[index] === undefined) return 1
    const order = compareIdentifier(a.prerelease[index], b.prerelease[index])
    if (order !== 0) return order
  }
  return 0
}

/**
 * Assert this DSH profile exposes the surface the bridge needs.
 *
 * Throws one stable, actionable error at plugin startup; the caller logs the
 * message and the profile stays unannounced.
 */
export function assertDshSupport({ version, ctx }) {
  const order = compareDshVersions(version, MIN_DSH_VERSION)
  if (order === null) {
    throw new Error(
      `WhaleRein Hub bridge requires DSH >= ${MIN_DSH_VERSION}; detected version "${String(version).slice(0, 32)}"`,
    )
  }
  if (order < 0) {
    throw new Error(
      `WhaleRein Hub bridge requires DSH >= ${MIN_DSH_VERSION}; detected ${version}`,
    )
  }
  const connection = ctx?.connection
  const webServer = ctx?.webServer
  if (typeof connection?.authenticatedUrl !== 'function' || typeof webServer?.getOrigin !== 'function') {
    throw new Error(
      `WhaleRein Hub bridge requires the DSH >= ${MIN_DSH_VERSION} authenticated web-peer surface`,
    )
  }
  return { version }
}
