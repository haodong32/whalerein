/**
 * Runtime directory policy: where a product's local endpoint lives, how the
 * private directory is verified, and how endpoints left behind by crashed
 * processes are cleaned up without ever following a symlink or deleting a live
 * endpoint.
 */

import { lstat, mkdir, readdir, unlink } from 'node:fs/promises'
import { connect } from 'node:net'
import { homedir } from 'node:os'
import { isAbsolute, join, resolve } from 'node:path'

import { toProduct } from './product.js'

const PLATFORM_ROOT = {
  darwin: '.whalerein-as',
  linux: 'whalerein-as',
  win32: 'whalerein-app-server',
}

function currentUid() {
  return typeof process.getuid === 'function' ? process.getuid() : undefined
}

function substituteVariables(value, { env, home }, depth = 0) {
  if (!value || depth > 4) return ''
  let unresolved = false
  const lookup = name => {
    const found = env[name]
    if (found !== undefined && found !== '') return found
    if (name === 'HOME' || name === 'USERPROFILE') return home
    return undefined
  }
  let text = value
  if (text === '~') text = home
  else if (text.startsWith('~/') || text.startsWith('~\\')) text = join(home, text.slice(2))
  text = text.replace(/\$\{([A-Za-z_][A-Za-z0-9_]*)(?::-([^}]*))?\}/g, (match, name, fallback) => {
    const found = lookup(name)
    if (found !== undefined) return found
    if (fallback === undefined) {
      unresolved = true
      return ''
    }
    const expanded = substituteVariables(fallback, { env, home }, depth + 1)
    if (expanded === null) {
      unresolved = true
      return ''
    }
    return expanded
  })
  text = text.replace(/\$([A-Za-z_][A-Za-z0-9_]*)/g, (match, name) => {
    const found = lookup(name)
    if (found === undefined) {
      unresolved = true
      return ''
    }
    return found
  })
  text = text.replace(/%([A-Za-z_][A-Za-z0-9_]*)%/g, (match, name) => {
    const found = lookup(name)
    if (found === undefined) {
      unresolved = true
      return ''
    }
    return found
  })
  return unresolved ? null : text
}

function expandPathTemplate(template, context) {
  const value = substituteVariables(template, context)
  if (value === null || !value || !isAbsolute(value)) return null
  return resolve(value)
}

/**
 * Resolve the private runtime directory for a product.
 *
 * Order: `WHALEREIN_APP_SERVER_RUN_DIR`, then every `product.runDirEnvs`
 * entry, then the per-platform default `<root>/<runDirName>`.
 */
export function runtimeDirectory({ product, env = process.env, platform = process.platform, home = homedir() } = {}) {
  const spec = toProduct(product)
  if (env.WHALEREIN_APP_SERVER_RUN_DIR) return resolve(env.WHALEREIN_APP_SERVER_RUN_DIR)
  for (const name of spec.runDirEnvs) {
    const value = env[name]
    if (value) return resolve(value)
  }
  if (platform === 'win32') {
    const local = env.LOCALAPPDATA || join(home, 'AppData', 'Local')
    return join(local, PLATFORM_ROOT.win32, 'run', spec.runDirName)
  }
  const root = platform === 'darwin'
    ? join(home, PLATFORM_ROOT.darwin)
    : join(env.XDG_RUNTIME_DIR || join(home, '.cache'), PLATFORM_ROOT.linux)
  return join(root, spec.runDirName)
}

/**
 * Legacy (transition-only) runtime directories a product's adapter still scans
 * for endpoints published by older package versions.
 */
export function legacyRuntimeDirectories({ product, env = process.env, platform = process.platform, home = homedir() } = {}) {
  const spec = toProduct(product)
  const context = { env, home }
  const directories = []
  for (const template of spec.legacyRunDirs[platform] ?? []) {
    const expanded = expandPathTemplate(template, context)
    if (expanded && !directories.includes(expanded)) directories.push(expanded)
  }
  return directories
}

/**
 * Create the runtime directory when necessary and prove it is a real, private,
 * user-owned directory (mode 0700, no symlink). Throws otherwise.
 */
export async function ensurePrivateDirectory(directory, uid = currentUid()) {
  await mkdir(directory, { recursive: true, mode: 0o700 })
  const info = await lstat(directory)
  if (!info.isDirectory() || (info.mode & 0o7777) !== 0o700 || (uid !== undefined && info.uid !== uid)) {
    throw new Error('app-server runtime directory must be a user-owned, non-symlink directory with mode 0700')
  }
}

/**
 * True when `path` is a non-symlink regular file or socket with exactly `mode`
 * permissions and (on POSIX) the expected owner.
 */
export async function isPrivateFile(path, { uid = currentUid(), mode = 0o600, socketOnly = false } = {}) {
  try {
    const info = await lstat(path)
    if (info.isSymbolicLink()) return false
    if (socketOnly ? !info.isSocket() : (!info.isFile() && !info.isSocket())) return false
    if ((info.mode & 0o7777) !== mode) return false
    if (uid !== undefined && info.uid !== uid) return false
    return true
  } catch {
    return false
  }
}

function probeEndpoint(path, timeoutMs) {
  return new Promise(resolveProbe => {
    const socket = connect(path)
    let settled = false
    const finish = alive => {
      if (settled) return
      settled = true
      socket.destroy()
      resolveProbe(alive)
    }
    // A timeout or transient OS error (EMFILE/ENFILE/ENOBUFS/EACCES) cannot
    // prove the endpoint dead, so only ECONNREFUSED/ENOENT confirms death.
    socket.setTimeout(timeoutMs, () => finish(true))
    socket.once('connect', () => finish(true))
    socket.once('error', error => {
      const dead = error?.code === 'ECONNREFUSED' || error?.code === 'ENOENT'
      finish(!dead)
    })
  })
}

/**
 * Remove endpoints under `directory` left by crashed same-user processes.
 *
 * Only entries that are non-symlink 0600 files owned by the current user are
 * considered. A socket is unlinked after a failed connect probe and a
 * re-`lstat` (dev/ino) check that keeps a racing new binder's socket. A paired
 * `<name>.token` is removed only together with a proven-dead socket; a token
 * whose socket is still alive is kept. Never throws.
 *
 * @returns {Promise<{removed: string[], kept: string[], unsafe?: string}>}
 */
export async function cleanupDeadEndpoints({
  directory,
  platform = process.platform,
  uid = currentUid(),
  connectTimeoutMs = 250,
  kinds = ['sock'],
  log,
} = {}) {
  const removed = []
  const kept = []
  if (!directory) return { removed, kept, unsafe: 'missing runtime directory' }
  // Windows pointer cleanup requires Owner-DACL verification through the native
  // helper; the JS kit deliberately does not unlink pipe pointers.
  if (platform === 'win32') return { removed, kept, skipped: 'windows' }
  try {
    const directoryInfo = await lstat(directory)
    if (directoryInfo.isSymbolicLink() || !directoryInfo.isDirectory()
        || (directoryInfo.mode & 0o7777) !== 0o700
        || (uid !== undefined && directoryInfo.uid !== uid)) {
      return { removed, kept, unsafe: 'runtime directory is not a private user-owned directory' }
    }
    const entries = await readdir(directory, { withFileTypes: true })
    const suffixes = kinds.map(kind => `.${kind}`)
    for (const entry of entries) {
      const suffix = suffixes.find(candidate => entry.name.endsWith(candidate))
      if (!suffix) continue
      const base = entry.name.slice(0, -suffix.length)
      const socketPath = join(directory, entry.name)
      const tokenPath = join(directory, `${base}.token`)
      const socketOnly = suffix === '.sock'
      if (!await isPrivateFile(socketPath, { uid, socketOnly })) {
        kept.push(socketPath)
        continue
      }
      const before = await lstat(socketPath)
      if (await probeEndpoint(socketPath, connectTimeoutMs)) {
        kept.push(socketPath)
        if (await isPrivateFile(tokenPath, { uid })) kept.push(tokenPath)
        continue
      }
      let after
      try {
        after = await lstat(socketPath)
      } catch {
        after = null
      }
      // A new binder may have replaced the socket between probe and unlink.
      if (!after || after.dev !== before.dev || after.ino !== before.ino) {
        kept.push(socketPath)
        continue
      }
      try {
        await unlink(socketPath)
        removed.push(socketPath)
      } catch (error) {
        if (error.code !== 'ENOENT') kept.push(socketPath)
      }
      if (await isPrivateFile(tokenPath, { uid })) {
        try {
          await unlink(tokenPath)
          removed.push(tokenPath)
        } catch (error) {
          if (error.code !== 'ENOENT') kept.push(tokenPath)
        }
      }
    }
    return { removed, kept }
  } catch (error) {
    if (error?.code === 'ENOENT') return { removed, kept }
    const code = typeof error?.code === 'string' && error.code ? error.code : 'error'
    log?.(`app-server endpoint cleanup failed (${code})`)
    return { removed, kept, unsafe: code }
  }
}
