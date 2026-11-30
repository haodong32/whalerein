// Owner-only bridge state for one DSH profile.
//
// Only the minimum is persisted: a registration base and slot that survive a
// restart, and the first Hub identity this profile enrolled. Announcements and
// the channel secret are per live process and are removed on dispose. Launch
// tokens, cookies and agent content are never written here.

import { createHash, randomBytes, randomUUID } from 'node:crypto'
import { mkdir, readFile, readdir, rename, unlink, writeFile } from 'node:fs/promises'
import { homedir } from 'node:os'
import { basename, dirname, join, resolve, sep } from 'node:path'
import { fileURLToPath } from 'node:url'

export function resolveDshHome(env = process.env) {
  const explicit = env.DSH_HOME
  if (typeof explicit === 'string' && explicit.trim() !== '') return resolve(explicit)
  const home = env.HOME || env.USERPROFILE || homedir()
  return join(home, '.dsh')
}

export function bridgePaths(home) {
  const root = join(home, 'whalerein-hub')
  const instances = join(root, 'instances')
  return { root, instances }
}

export async function ensurePrivateDir(path) {
  // `mode` applies when the directory is created; an existing directory keeps
  // its operator-selected mode. The enclosing user profile is the same-user
  // fence on filesystems without POSIX permissions.
  await mkdir(path, { recursive: true, mode: 0o700 })
}

export async function writePrivateFile(path, contents) {
  await ensurePrivateDir(dirname(path))
  const temp = `${path}.${randomUUID()}.tmp`
  await writeFile(temp, contents, { mode: 0o600, flag: 'wx' })
  await rename(temp, path)
}

export async function readJson(path) {
  try {
    return JSON.parse(await readFile(path, 'utf8'))
  } catch {
    return null
  }
}

/**
 * Identify this process's profile.
 *
 * Precedence: explicit environment (tests and launchers), the module's own
 * profile `node_modules` location, then a unique profile that resolves this
 * package. No heuristic ever invents a second profile.
 */
export async function detectProfile({ env = process.env, moduleUrl = import.meta.url, home } = {}) {
  const explicit = env.DSH_PROFILE || env.WHALEREIN_DSH_PROFILE
  if (typeof explicit === 'string' && explicit.trim() !== '') return explicit.trim()

  const modulePath = fileURLToPath(moduleUrl)
  const marker = `${sep}node_modules${sep}`
  const at = modulePath.lastIndexOf(marker)
  if (at > 0) {
    const candidate = modulePath.slice(0, at)
    if (basename(candidate) !== 'node_modules') {
      const manifest = await readJson(join(candidate, 'package.json'))
      if (manifest) return basename(candidate)
    }
  }

  const profilesDir = join(home, 'profiles')
  let entries = []
  try {
    entries = await readdir(profilesDir, { withFileTypes: true })
  } catch {
    return 'web'
  }
  const matches = []
  for (const entry of entries) {
    if (!entry.isDirectory()) continue
    const manifestPath = join(profilesDir, entry.name, 'node_modules', '@whalerein', 'hub-dsh-bridge', 'package.json')
    const manifest = await readJson(manifestPath)
    if (manifest?.name === '@whalerein/hub-dsh-bridge') matches.push(entry.name)
  }
  return matches.length === 1 ? matches[0] : 'web'
}

/**
 * Choose a registration slot so two simultaneously running processes of one
 * profile never claim the same registration. A restart with no live sibling
 * reuses slot 1 and keeps its registration identity.
 */
export function chooseSlot(existingLiveSlots) {
  const used = new Set(existingLiveSlots)
  for (let slot = 1; slot <= 8; slot += 1) {
    if (!used.has(slot)) return slot
  }
  return 9
}

export async function loadRegistration({ home, profile, liveSlots = [], instanceId, random = randomBytes }) {
  const { instances } = bridgePaths(home)
  await ensurePrivateDir(instances)
  const path = join(instances, `${sanitizeProfile(profile)}-registration.json`)
  const stored = (await readJson(path)) ?? {}
  const base = typeof stored.base === 'string' && stored.base.length >= 16 ? stored.base : random(16).toString('hex')
  const slot = chooseSlot(liveSlots)
  const registrationId = slot === 1 ? base : `${base}-${slot}`
  const state = {
    profile,
    base,
    slot,
    registration_id: registrationId,
    hub_id: typeof stored.hub_id === 'string' && stored.hub_id !== '' ? stored.hub_id : null,
    created_at_unix_ms: stored.created_at_unix_ms ?? Date.now(),
    instance_id: instanceId,
  }
  await writePrivateFile(path, JSON.stringify(state, null, 2))
  return { path, state }
}

export async function trustHub(registrationPath, state, hubId) {
  const next = { ...state, hub_id: hubId }
  await writePrivateFile(registrationPath, JSON.stringify(next, null, 2))
  return next
}

export async function revokeRegistration(registrationPath, state) {
  const next = { ...state, hub_id: null }
  await writePrivateFile(registrationPath, JSON.stringify(next, null, 2))
  return next
}

export function announcementPaths(home, profile, instanceId) {
  const { instances } = bridgePaths(home)
  const stem = `${sanitizeProfile(profile)}-${instanceId}`
  return {
    announce: join(instances, `${stem}.json`),
    secret: join(instances, `${stem}.secret`),
    enrollment: join(instances, `${sanitizeProfile(profile)}-${instanceId}.enrollment.json`),
  }
}

export async function publishAnnouncement(paths, announcement, secretHex) {
  await writePrivateFile(paths.secret, `${secretHex}\n`)
  await writePrivateFile(paths.announce, JSON.stringify(announcement, null, 2))
}

export async function removeAnnouncement(paths) {
  await unlink(paths.announce).catch(() => {})
  await unlink(paths.secret).catch(() => {})
  await unlink(paths.enrollment).catch(() => {})
}

export function sanitizeProfile(profile) {
  return String(profile).replace(/[^A-Za-z0-9._-]/g, '_')
}

/** Opaque registration key for diagnostics; never a path. */
export function registrationKey(profile, registrationId) {
  return createHash('sha256').update(`${profile}\u001f${registrationId}`).digest('hex').slice(0, 16)
}