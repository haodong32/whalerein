/**
 * Identity for the OpenCode v2 app server.
 *
 * OpenCode has no durable profile store: the workspace directory the location
 * serves is the profile dimension. The kit derives the profile ID from
 * `profileId.derive`, canonical paths and the incarnation; this module owns the
 * OpenCode parts: config-directory resolution, profile-name sanitizing, and the
 * minimum-version gate against `ctx.app.version`.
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
 * Build the RFC v1 handshake identity for one OpenCode v2 location instance.
 *
 * `version` comes from `ctx.app.version` (or may be overridden by tests) and is
 * gated against `MIN_OPENCODE_VERSION`.
 */
export async function createIdentity({ directory, version, configDir, env, home } = {}) {
  if (typeof directory !== 'string' || directory.length === 0) {
    throw new Error('OpenCode app server requires the served directory')
  }
  let canonicalDirectory
  try {
    canonicalDirectory = await realpath(directory)
  } catch {
    throw new Error('OpenCode app server requires the served directory to exist')
  }
  assertMinimumVersion(version, MIN_OPENCODE_VERSION, MINIMUM_VERSION_MESSAGE)
  const canonicalConfig = typeof configDir === 'string' && configDir.length > 0 ? configDir : configDirectory({ env, home })
  return createKitIdentity({
    product: OPENCODE_PRODUCT,
    profileContext: {
      dir: canonicalDirectory,
      home: canonicalConfig,
      name: sanitizeProfile(basename(canonicalDirectory)),
    },
    describeVersion: () => version,
  })
}
