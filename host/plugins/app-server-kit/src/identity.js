/**
 * Product identity: durable profile ID, per-process incarnation, home directory
 * and the version-gate helpers products use before starting a server.
 */

import { createHash, randomBytes } from 'node:crypto'
import { link, mkdir, readFile, realpath, unlink, writeFile } from 'node:fs/promises'
import { dirname, isAbsolute, join } from 'node:path'

import { toProduct } from './product.js'

const PROFILE_ID = /^[a-f0-9]{32,64}$/
const VERSION = /^v?(\d+)\.(\d+)\.(\d+)(?:-([0-9A-Za-z.-]+))?(?:\+[0-9A-Za-z.-]+)?$/

/** SHA-256 hex digest of a canonical profile path. */
export function profileHash(path) {
  return createHash('sha256').update(path).digest('hex')
}

function validateProfileId(value, pattern = PROFILE_ID) {
  const id = value.trim()
  if (!pattern.test(id)) throw new Error('Invalid app-server profile ID')
  return id
}

/**
 * Resolve the profile ID for a product spec: `profileId.derive(canonicalDir)`
 * for workspace-based products (no durable file is read or written), else the
 * durable `<profileDir>/run/profile-id` file.
 */
async function resolveProfileId(profileDir, spec) {
  if (typeof spec?.derive === 'function') {
    const derived = await spec.derive(profileDir)
    if (typeof derived !== 'string') throw new Error('Invalid app-server profile ID')
    return validateProfileId(derived)
  }
  return loadDurableProfileId(profileDir, spec ?? {})
}

/**
 * Read or create the durable profile ID under `<profileDir>/run/profile-id`.
 *
 * The ID is published with a no-replace hard link so concurrent launches never
 * observe a partially written file. On a read-only profile it falls back to the
 * canonical profile hash (disable with `fallbackToHash: false`).
 */
export async function loadDurableProfileId(profileDir, {
  file = 'run/profile-id',
  validate,
  fallbackToHash = true,
} = {}) {
  const canonical = await realpath(profileDir)
  const path = isAbsolute(file) ? file : join(canonical, file)
  const directory = dirname(path)
  const id = randomBytes(16).toString('hex')
  const temporary = join(directory, `.${id}.tmp`)
  const check = typeof validate === 'function'
    ? value => {
        const result = validate(value.trim())
        if (result === false) throw new Error('Invalid app-server profile ID')
        return result === undefined || result === true ? value.trim() : String(result)
      }
    : value => validateProfileId(value, validate instanceof RegExp ? validate : PROFILE_ID)
  try {
    const existing = await readFile(path, 'utf8').catch(error => {
      if (error.code !== 'ENOENT') throw error
      return null
    })
    if (existing !== null) return check(existing)
    await mkdir(directory, { recursive: true, mode: 0o700 })
    await writeFile(temporary, `${id}\n`, { flag: 'wx', mode: 0o600 })
    try {
      await link(temporary, path)
      return id
    } catch (error) {
      if (error.code !== 'EEXIST') throw error
      return check(await readFile(path, 'utf8'))
    } finally {
      await unlink(temporary)
    }
  } catch (error) {
    if (fallbackToHash && ['EACCES', 'EPERM', 'EROFS'].includes(error.code)) return profileHash(canonical)
    throw error
  }
}

/** Parse a semantic version into `{core, prerelease}`; `null` when invalid. */
export function parseVersion(version) {
  if (typeof version !== 'string') return null
  const match = VERSION.exec(version)
  if (!match) return null
  const core = match.slice(1, 4).map(Number)
  if (core.some(value => !Number.isSafeInteger(value))) return null
  const prerelease = match[4] === undefined ? [] : match[4].split('.')
  if (prerelease.some(identifier => !identifier)) return null
  return { core, prerelease }
}

function asVersion(value) {
  return typeof value === 'string' ? parseVersion(value) : value
}

/**
 * Semver precedence: numeric core, then a release outranks its prereleases,
 * then identifier-by-identifier (numeric < alphanumeric; shorter prefix lower).
 */
export function compareVersions(left, right) {
  const a = asVersion(left)
  const b = asVersion(right)
  if (!a || !b) throw new Error('compareVersions requires two valid semantic versions')
  for (let index = 0; index < 3; index += 1) {
    if (a.core[index] !== b.core[index]) return a.core[index] - b.core[index]
  }
  if (!a.prerelease.length || !b.prerelease.length) {
    return b.prerelease.length - a.prerelease.length
  }
  for (let index = 0; index < Math.min(a.prerelease.length, b.prerelease.length); index += 1) {
    const first = a.prerelease[index]
    const second = b.prerelease[index]
    if (first === second) continue
    const firstNumeric = /^\d+$/.test(first)
    const secondNumeric = /^\d+$/.test(second)
    if (firstNumeric && secondNumeric) return Number(first) - Number(second)
    if (firstNumeric) return -1
    if (secondNumeric) return 1
    return first < second ? -1 : 1
  }
  return a.prerelease.length - b.prerelease.length
}

/** Throw when `version` is missing or lower than `minimum`. */
export function assertMinimumVersion(version, minimum, message) {
  const target = parseVersion(minimum)
  if (!target) throw new Error(`app server minimum version ${minimum} is invalid`)
  const parsed = parseVersion(version)
  if (!parsed || compareVersions(parsed, target) < 0) {
    throw new Error(message ?? `app server requires ${minimum} or later`)
  }
}

/**
 * Build the generic identity object spread into the `initialize` result.
 *
 * `describeVersion` may be a function of the profile context or a version
 * string; when it yields a version the identity carries `product_version`
 * (an additive field clients may ignore).
 */
export async function createIdentity({ product, profileContext, describeVersion, minimumVersion } = {}) {
  const spec = toProduct(product)
  const { dir, home, name } = profileContext ?? {}
  if (![dir, home, name].every(value => typeof value === 'string' && value.length > 0)) {
    throw new Error('The app server requires a profile context')
  }
  const profileDir = await realpath(dir)
  const homeDir = await realpath(home)
  const version = typeof describeVersion === 'function' ? await describeVersion(profileContext) : describeVersion
  if (version !== undefined && version !== null) {
    if (minimumVersion !== undefined) {
      assertMinimumVersion(version, minimumVersion, `app server requires ${minimumVersion} or later`)
    }
  }
  const identity = {
    profile: name,
    profile_id: await resolveProfileId(profileDir, spec.profileId),
    profile_dir: profileDir,
    home_dir: homeDir,
    incarnation_id: randomBytes(16).toString('hex'),
    pid: process.pid,
    started_at_unix_ms: Date.now(),
  }
  if (version !== undefined && version !== null) identity.product_version = String(version)
  return identity
}
