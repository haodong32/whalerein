/**
 * Identity for the OpenCode v2 app server.
 *
 * OpenCode v2 runs a single background server process across all opened
 * workspaces. The plugin exposes one installation-wide Agent (`profile: "Local"`)
 * keyed by the canonical OpenCode config directory, matching `Codex · Local`
 * and letting mobile clients group sessions by each session's `cwd`.
 */

import { mkdir, realpath } from 'node:fs/promises'

import { assertMinimumVersion, createIdentity as createKitIdentity } from '@whalerein/app-server-kit'

import { MIN_OPENCODE_VERSION } from './constants.js'
import { deriveProfileId, OPENCODE_PRODUCT } from './product.js'

export { deriveProfileId }

export const DEFAULT_PROFILE = 'Local'
const MINIMUM_VERSION_MESSAGE = `OpenCode app server requires OpenCode ${MIN_OPENCODE_VERSION} or later`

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

async function canonicalizeConfig(path) {
  await mkdir(path, { recursive: true })
  return realpath(path)
}

/**
 * Build the RFC v1 handshake identity for the OpenCode v2 installation.
 */
export async function createIdentity({ version, configDir, env, home, profile = DEFAULT_PROFILE } = {}) {
  assertMinimumVersion(version, MIN_OPENCODE_VERSION, MINIMUM_VERSION_MESSAGE)
  const rawConfig = typeof configDir === 'string' && configDir.length > 0 ? configDir : configDirectory({ env, home })
  const canonicalConfig = await canonicalizeConfig(rawConfig)
  return createKitIdentity({
    product: OPENCODE_PRODUCT,
    profileContext: {
      dir: canonicalConfig,
      home: canonicalConfig,
      name: profile,
    },
    describeVersion: () => version,
  })
}
