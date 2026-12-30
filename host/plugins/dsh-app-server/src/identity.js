import { createHash, randomBytes } from 'node:crypto'
import { createRequire } from 'node:module'
import { dirname, join } from 'node:path'
import { readFileSync, realpathSync } from 'node:fs'

import { createIdentity as createKitIdentity, loadDurableProfileId } from '@whalerein/app-server-kit'

import { DSH_PRODUCT } from './product.js'
import { MIN_DSH_VERSION } from './constants.js'

export { loadDurableProfileId }

// The durable profile ID and the incarnation live in the kit; this module owns
// only the DSH-specific parts: native version detection, the minimum-version
// gate, and the RFC v1 handshake identity fields.
export function profileHash(path) {
  return createHash('sha256').update(path).digest('hex')
}

export function detectDshVersion(installAnchor) {
  if (typeof installAnchor === 'string') {
    try {
      const manifest = JSON.parse(readFileSync(installAnchor, 'utf8'))
      if (manifest.name === '@deepseek-ai/dsh') return manifest.version
    } catch {
      // The installation anchor can belong to an embedding executable.
    }
  }
  try {
    return createRequire(import.meta.url)('@deepseek-ai/dsh/package.json').version
  } catch {
    const executable = realpathSync(process.argv[1])
    const manifest = JSON.parse(readFileSync(join(dirname(dirname(executable)), 'package.json'), 'utf8'))
    if (manifest.name === '@deepseek-ai/dsh') return manifest.version
    throw new Error('Cannot determine the running DSH version')
  }
}

function parseDshVersion(version) {
  const match = /^v?(\d+)\.(\d+)\.(\d+)(?:-([0-9A-Za-z.-]+))?(?:\+[0-9A-Za-z.-]+)?$/.exec(version)
  if (!match) return null
  const core = match.slice(1, 4).map(Number)
  if (core.some(value => !Number.isSafeInteger(value))) return null
  const prerelease = match[4] === undefined ? [] : match[4].split('.')
  if (prerelease.some(identifier => !identifier)) return null
  return { core, prerelease }
}

// Semver precedence: numeric core, then a release outranks its prereleases,
// then identifier-by-identifier (numeric < alphanumeric; shorter prefix lower).
function compareDshVersions(left, right) {
  for (let index = 0; index < 3; index += 1) {
    if (left.core[index] !== right.core[index]) return left.core[index] - right.core[index]
  }
  if (!left.prerelease.length || !right.prerelease.length) {
    return right.prerelease.length - left.prerelease.length
  }
  for (let index = 0; index < Math.min(left.prerelease.length, right.prerelease.length); index += 1) {
    const a = left.prerelease[index]
    const b = right.prerelease[index]
    if (a === b) continue
    const aNumeric = /^\d+$/.test(a)
    const bNumeric = /^\d+$/.test(b)
    if (aNumeric && bNumeric) return Number(a) - Number(b)
    if (aNumeric) return -1
    if (bNumeric) return 1
    return a < b ? -1 : 1
  }
  return left.prerelease.length - right.prerelease.length
}

export function assertDshVersion(version, minimum = MIN_DSH_VERSION) {
  const parsed = parseDshVersion(version)
  const target = parseDshVersion(minimum)
  if (!target) throw new Error(`DSH app server minimum version ${minimum} is invalid`)
  if (!parsed || compareDshVersions(parsed, target) < 0) {
    throw new Error(`DSH app server requires DSH ${minimum} or later`)
  }
}

/**
 * Build the RFC v1 handshake identity. The kit derives the durable profile ID,
 * canonical paths and incarnation; DSH adds the product description fields,
 * the native version and the legacy `home_dir`/`dsh_version` wire names.
 */
export async function createIdentity(profileContext, version = detectDshVersion(profileContext?.installAnchor)) {
  assertDshVersion(version)
  const base = await createKitIdentity({
    product: DSH_PRODUCT,
    profileContext,
    describeVersion: () => version,
  })
  return {
    ...base,
    product: DSH_PRODUCT.product,
    display_name: DSH_PRODUCT.displayName,
    projection: DSH_PRODUCT.projection,
    home_dir: base.home_dir ?? base.dsh_home,
    dsh_version: version,
  }
}
