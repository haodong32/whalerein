import { createHash, randomBytes } from 'node:crypto'
import { createRequire } from 'node:module'
import { dirname, join } from 'node:path'
import { readFileSync, realpathSync } from 'node:fs'
import { link, mkdir, readFile, realpath, unlink, writeFile } from 'node:fs/promises'
import { MIN_DSH_VERSION } from './constants.js'

export function profileHash(path) {
  return createHash('sha256').update(path).digest('hex')
}

export async function loadProfileId(profileDir) {
  const canonical = await realpath(profileDir)
  const directory = join(canonical, 'run')
  const path = join(directory, 'profile-id')
  const id = randomBytes(16).toString('hex')
  const temporary = join(directory, `.${id}.tmp`)
  try {
    const existing = await readFile(path, 'utf8').catch(error => {
      if (error.code !== 'ENOENT') throw error
      return null
    })
    if (existing !== null) return validateProfileId(existing)
    await mkdir(directory, { recursive: true, mode: 0o700 })
    // Publish a fully written inode with a no-replace link. Readers cannot
    // observe an empty ID when two DSH processes launch together.
    await writeFile(temporary, `${id}\n`, { flag: 'wx', mode: 0o600 })
    try {
      await link(temporary, path)
      return id
    } catch (error) {
      if (error.code !== 'EEXIST') throw error
      return validateProfileId(await readFile(path, 'utf8'))
    } finally {
      await unlink(temporary)
    }
  } catch (error) {
    if (['EACCES', 'EPERM', 'EROFS'].includes(error.code)) return profileHash(canonical)
    throw error
  }
}

function validateProfileId(value) {
  const id = value.trim()
  if (!/^[a-f0-9]{32,64}$/.test(id)) throw new Error('Invalid DSH app-server profile ID')
  return id
}

function detectDshVersion(installAnchor) {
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

export async function createIdentity(profileContext, version = detectDshVersion(profileContext?.installAnchor)) {
  assertDshVersion(version)
  const { dir, home, name } = profileContext ?? {}
  if (![dir, home, name].every(value => typeof value === 'string' && value.length > 0)) {
    throw new Error('The DSH app server requires a profile context')
  }
  const dshHome = await realpath(home)
  const profileDir = await realpath(dir)
  return {
    dsh_version: version,
    profile: name,
    profile_id: await loadProfileId(profileDir),
    profile_dir: profileDir,
    dsh_home: dshHome,
    incarnation_id: randomBytes(16).toString('hex'),
    pid: process.pid,
    started_at_unix_ms: Date.now(),
  }
}
