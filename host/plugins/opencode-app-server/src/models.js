/**
 * Model catalog, session model read and native session model selection for
 * OpenCode v2.
 *
 * OpenCode v2 exposes `ctx.model.list()`, `ctx.provider.list()`,
 * `ctx.model.default()`, `ctx.session.get({ sessionID })` (which carries the
 * session's persisted `model` ref), and `ctx.session.switchModel({ sessionID,
 * model: { providerID, id } })`.
 */

import { ERROR, rpcError } from '@whalerein/app-server-kit'

import { normalizeModelCatalog, selectionFromModelRef } from './normalize.js'

function sameSelection(left, right) {
  return Boolean(left && right && left.provider === right.provider && left.model === right.model)
}

function lastAssistantModel(messages) {
  if (!Array.isArray(messages)) return null
  for (let index = messages.length - 1; index >= 0; index -= 1) {
    const msg = messages[index]
    if (msg?.type !== 'assistant') continue
    return selectionFromModelRef(msg.model)
  }
  return null
}

/**
 * Create the model bridge for one OpenCode v2 plugin instance.
 *
 * @param {object} options
 * @param {object} options.client wrapped OpenCode v2 client
 */
export function createModels({ client } = {}) {
  let catalog

  function loadCatalog() {
    if (!catalog) {
      catalog = Promise.all([
        client.modelList(),
        client.providerList().catch(() => []),
        client.modelDefault().catch(() => null),
      ]).then(([models, providers, defaultModel]) => normalizeModelCatalog({ models, providers, defaultModel }))
      catalog.catch(() => { catalog = undefined })
    }
    return catalog
  }

  function invalidateCatalog() {
    catalog = undefined
  }

  async function list() {
    return loadCatalog()
  }

  async function read(params = {}) {
    const sessionId = params.session_id
    if (typeof sessionId !== 'string' || sessionId.length === 0) {
      throw rpcError(ERROR.INVALID_PARAMS, 'invalid session_id')
    }
    const [session, messages, catalogValue] = await Promise.all([
      client.sessionGet(sessionId),
      client.sessionContext(sessionId),
      loadCatalog().catch(() => null),
    ])
    const lastUsed = lastAssistantModel(messages)
    const next = selectionFromModelRef(session?.model)
    const pending = next !== null && !sameSelection(next, lastUsed) ? next : null
    return {
      pending,
      last_used: lastUsed,
      default_selection: catalogValue?.default_selection ?? null,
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
    if (params.effort !== undefined && params.effort !== null) {
      throw rpcError(ERROR.INVALID_PARAMS, 'invalid model selection')
    }
    const catalogValue = await loadCatalog()
    const group = catalogValue.groups.find(candidate => candidate.id === provider)
    if (!group || !group.models.some(candidate => candidate.id === model)) {
      throw rpcError(ERROR.INVALID_PARAMS, 'invalid model selection')
    }
    await client.sessionSwitchModel(sessionId, { providerID: provider, id: model })
    return {
      selected: { provider, model },
      effect_scope: catalogValue.effect_scope,
      default_persistence: 'unconfirmed',
    }
  }

  function clear() {
    catalog = undefined
  }

  const methods = {
    'model.list': list,
    'model.read': read,
    'model.select': select,
  }

  return { list, read, select, invalidateCatalog, clear, methods }
}
