/**
 * Model catalog, session model read and plugin-local selection.
 *
 * OpenCode's v1 SDK exposes the provider catalog and the model used by the last
 * assistant message, but no set-model endpoint. `model.select` therefore stores
 * a per-session override that `session.send` applies to the next prompt and
 * reports `effect_scope:"next_message"`/`default_persistence:"unconfirmed"`: it
 * never claims to have changed durable native session state.
 */

import { ERROR, rpcError } from '@whalerein/app-server-kit'

import { normalizeModelCatalog } from './normalize.js'

function selectionOf(provider, model) {
  return { provider, model }
}

function sameSelection(left, right) {
  return Boolean(left && right && left.provider === right.provider && left.model === right.model)
}

function assistantModel(rows) {
  if (!Array.isArray(rows)) return null
  for (let index = rows.length - 1; index >= 0; index -= 1) {
    const info = rows[index]?.info
    if (info?.role !== 'assistant') continue
    const provider = typeof info.providerID === 'string' ? info.providerID : ''
    const model = typeof info.modelID === 'string' ? info.modelID : ''
    if (provider.length > 0 && model.length > 0) return selectionOf(provider, model)
    return null
  }
  return null
}

/**
 * Create the model bridge for one plugin instance.
 *
 * @param {object} options
 * @param {object} options.client wrapped OpenCode client
 */
function configuredSelection(config) {
  const value = config?.model
  if (typeof value !== 'string' || value.length === 0) return null
  const separator = value.indexOf('/')
  if (separator <= 0 || separator === value.length - 1) return null
  return { provider: value.slice(0, separator), model: value.slice(separator + 1) }
}

export function createModels({ client } = {}) {
  const overrides = new Map()
  let catalog
  let configSelection = null
  let configProbed = false

  /**
   * Capture the instance's resolved config from OpenCode's `config` hook. The
   * project/global `model` is the authoritative default selection; the bundled
   * provider default (`config.providers().default`, e.g. OpenCode's own Zen
   * model) must not silently override the user's configured provider.
   */
  function setConfig(config) {
    const selection = configuredSelection(config)
    // The resolved `config` hook is authoritative: an absent project model
    // clears any earlier probe result instead of keeping a stale selection.
    configSelection = selection
    configProbed = true
    return selection
  }

  /**
   * The configured default, with a native `config.get` probe when the `config`
   * hook has not fired yet (the transport socket can accept a very fast client
   * a few milliseconds before OpenCode finishes the instance-initialization
   * hooks). The probe is only attempted once.
   */
  async function configuredDefault() {
    if (configSelection) return configSelection
    if (configProbed) return null
    configProbed = true
    try {
      const config = await client.configGet()
      const selection = configuredSelection(config)
      if (selection) configSelection = selection
      return selection
    } catch {
      return null
    }
  }

  async function defaultSelection() {
    const configured = await configuredDefault()
    if (configured) return configured
    const catalogValue = await loadCatalog().catch(() => null)
    return catalogValue?.default_selection ?? null
  }

  function loadCatalog() {
    if (!catalog) {
      catalog = client.providers().then(payload => normalizeModelCatalog(payload))
      catalog.catch(() => { catalog = undefined })
    }
    return catalog
  }

  async function list() {
    const catalogValue = await loadCatalog()
    const configured = await configuredDefault()
    return { ...catalogValue, default_selection: configured ?? catalogValue.default_selection }
  }

  async function read(params = {}) {
    const sessionId = params.session_id
    if (typeof sessionId !== 'string' || sessionId.length === 0) {
      throw rpcError(ERROR.INVALID_PARAMS, 'invalid session_id')
    }
    const rows = await client.sessionMessages(sessionId)
    const lastUsed = assistantModel(rows)
    const next = overrides.get(sessionId) ?? null
    const pending = next !== null && lastUsed !== null && !sameSelection(next, lastUsed) ? next : null
    return {
      pending,
      last_used: lastUsed,
      default_selection: await defaultSelection(),
      default_is_fallback: next === null,
      next,
      pending_known: !(next !== null && lastUsed !== null && sameSelection(next, lastUsed)),
    }
  }

  async function select(params = {}) {
    const sessionId = params.session_id
    if (typeof sessionId !== 'string' || sessionId.length === 0) {
      throw rpcError(ERROR.INVALID_PARAMS, 'invalid session_id')
    }
    const provider = params.provider
    const model = params.model
    if (typeof provider !== 'string' || provider.length === 0 || typeof model !== 'string' || model.length === 0) {
      throw rpcError(ERROR.INVALID_PARAMS, 'invalid model selection')
    }
    // The v1 surface has no reasoning-effort selector; faking one would lie.
    if (params.effort !== undefined && params.effort !== null) {
      throw rpcError(ERROR.INVALID_PARAMS, 'invalid model selection')
    }
    const catalogValue = await loadCatalog()
    const group = catalogValue.groups.find(candidate => candidate.id === provider)
    if (!group || !group.models.some(candidate => candidate.id === model)) {
      throw rpcError(ERROR.INVALID_PARAMS, 'invalid model selection')
    }
    overrides.set(sessionId, selectionOf(provider, model))
    return {
      selected: selectionOf(provider, model),
      effect_scope: catalogValue.effect_scope,
      default_persistence: 'unconfirmed',
    }
  }

  /** The plugin-local override applied to the next `session.send`. */
  function overrideFor(sessionId) {
    return overrides.get(sessionId) ?? null
  }

  /** The configured or catalog default, used when the session has no model. */
  async function catalogDefault() {
    return defaultSelection()
  }

  /** The body model for `session.promptAsync`: selection or native session model. */
  async function sendModel(sessionId, sessionModel) {
    const selection = overrideFor(sessionId) ?? sessionModel ?? await catalogDefault()
    if (!selection) return undefined
    return { providerID: selection.provider, modelID: selection.model }
  }

  function forget(sessionId) {
    overrides.delete(sessionId)
  }

  function clear() {
    overrides.clear()
    catalog = undefined
  }

  const methods = {
    'model.list': list,
    'model.read': read,
    'model.select': select,
  }

  return { list, read, select, overrideFor, catalogDefault, sendModel, setConfig, forget, clear, methods }
}
