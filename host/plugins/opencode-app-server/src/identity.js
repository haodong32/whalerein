/**
 * Identity for the OpenCode app server.
 *
 * OpenCode has no durable profile store: the workspace directory the instance
 * serves is the profile dimension. The kit derives the profile ID from
 * `profileId.derive`, canonical paths and the incarnation; this module owns the
 * OpenCode parts: config-directory resolution, profile-name sanitizing, the
 * native version probe and the minimum-version gate.
 */

import { basename } from 'node:path'
import { realpath } from 'node:fs/promises'

import { assertMinimumVersion, createIdentity as createKitIdentity } from '@whalerein/app-server-kit'

import { MIN_OPENCODE_VERSION } from './constants.js'
import { deriveProfileId, OPENCODE_PRODUCT } from './product.js'

export { deriveProfileId }

const PROFILE_SEGMENT = /[^A-Za-z0-9._-]/g
const MAX_PROFILE_LENGTH = 64
const MINIMUM_VERSION_MESSAGE = `OpenCode app server requires OpenCode ${MIN_OPENCODE_VERSION} or later`

/**
 * Sanitize a workspace directory name into the display-only `profile` value:
 * `[A-Za-z0-9._-]`, at most 64 characters, empty becomes `root`.
 */
export function sanitizeProfile(name) {
  const value = typeof name === 'string' ? name.replace(PROFILE_SEGMENT, '-').slice(0, MAX_PROFILE_LENGTH) : ''
  return value.length > 0 ? value : 'root'
}

/** Resolve the OpenCode config directory from the same inputs OpenCode uses. */
export function configDirectory({ env = process.env, home } = {}) {
  if (typeof env.XDG_CONFIG_HOME === 'string' && env.XDG_CONFIG_HOME.length > 0) {
    return `${env.XDG_CONFIG_HOME.replace(/\/+$/, '')}/opencode`
  }
  const userHome = typeof home === 'string' && home.length > 0 ? home : env.HOME
  if (typeof userHome !== 'string' || userHome.length === 0) {
    throw new Error('Cannot determine the OpenCode configuration directory')
  }
  return `${userHome.replace(/\/+$/, '')}/.config/opencode`
}

/**
 * Read the OpenCode version from the instance's unauthenticated loopback health
 * endpoint and fail closed below the pinned minimum. The same value becomes the
 * handshake's `product_version`.
 */
export async function detectServerVersion(serverUrl, fetchImpl = globalThis.fetch) {
  if (typeof fetchImpl !== 'function') throw new Error(MINIMUM_VERSION_MESSAGE)
  const base = typeof serverUrl === 'string' ? serverUrl : serverUrl?.href
  let url
  try {
    url = new URL('/global/health', base)
  } catch {
    throw new Error(MINIMUM_VERSION_MESSAGE)
  }
  let response
  try {
    response = await fetchImpl(url)
  } catch {
    throw new Error(MINIMUM_VERSION_MESSAGE)
  }
  if (!response || response.ok !== true) throw new Error(MINIMUM_VERSION_MESSAGE)
  let payload
  try {
    payload = await response.json()
  } catch {
    throw new Error(MINIMUM_VERSION_MESSAGE)
  }
  const version = payload?.version
  assertMinimumVersion(version, MIN_OPENCODE_VERSION, MINIMUM_VERSION_MESSAGE)
  return version
}

/**
 * Build the RFC v1 handshake identity for one OpenCode directory instance.
 *
 * `version` may be injected by tests; otherwise it is probed from
 * `/global/health` (a global route) and gated. The identity fails closed on an
 * older OpenCode.
 *
 * The product home is resolved from OpenCode's documented XDG config-directory
 * rule rather than `client.path.get().config`. Verified on OpenCode 1.19.6:
 * `server()` runs inside instance creation, so any *instance-scoped* native call
 * made from it (including `path.get`) waits for the very instance that is
 * waiting for the plugin and deadlocks. `/global/health` is not instance-scoped
 * and is safe.
 */
export async function createIdentity({ directory, serverUrl, version, fetchImpl, configDir, env, home } = {}) {
  if (typeof directory !== 'string' || directory.length === 0) {
    throw new Error('OpenCode app server requires the served directory')
  }
  let canonicalDirectory
  try {
    canonicalDirectory = await realpath(directory)
  } catch {
    throw new Error('OpenCode app server requires the served directory to exist')
  }
  const productVersion = version ?? await detectServerVersion(serverUrl, fetchImpl)
  if (version !== undefined && version !== null) assertMinimumVersion(productVersion, MIN_OPENCODE_VERSION, MINIMUM_VERSION_MESSAGE)
  const canonicalConfig = typeof configDir === 'string' && configDir.length > 0 ? configDir : configDirectory({ env, home })
  const base = await createKitIdentity({
    product: OPENCODE_PRODUCT,
    profileContext: {
      dir: canonicalDirectory,
      home: canonicalConfig,
      name: sanitizeProfile(basename(canonicalDirectory)),
    },
    describeVersion: () => productVersion,
  })
  return base
}
