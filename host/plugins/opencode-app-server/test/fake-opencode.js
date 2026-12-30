/**
 * In-memory fake of the OpenCode 1.19.6 plugin client used by unit tests.
 *
 * It models the narrow native surface the plugin consumes (path, session,
 * config, app, permission reply) and records calls so tests can assert the
 * native effects. The event hook is captured from the plugin and driven
 * directly; no socket or network is involved.
 */

import { mkdir, mkdtemp, realpath } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

export function message(id, sessionID, role, overrides = {}) {
  const base = {
    id,
    sessionID,
    role,
    time: { created: 1_700_000_000_000 },
    ...overrides,
  }
  if (role === 'assistant') {
    Object.assign(base, {
      parentID: overrides.parentID ?? 'user-1',
      providerID: overrides.providerID ?? 'fake',
      modelID: overrides.modelID ?? 'fake-model',
      mode: 'build',
      path: { cwd: '/tmp', root: '/' },
      cost: 0,
      tokens: { input: 0, output: 0, reasoning: 0, cache: { read: 0, write: 0 } },
      ...overrides,
    })
  }
  return base
}

export function textPart(id, sessionID, messageID, text, overrides = {}) {
  return { id, sessionID, messageID, type: 'text', text, ...overrides }
}

/** Create a temporary OpenCode instance fixture with a config directory. */
export async function createFixture() {
  const root = await realpath(await mkdtemp(join(tmpdir(), 'whalerein-oc-unit-')))
  const directory = join(root, 'project')
  const configDir = join(root, 'config', 'opencode')
  await mkdir(directory, { recursive: true })
  await mkdir(configDir, { recursive: true })
  return { root, directory: await realpath(directory), configDir: await realpath(configDir) }
}

/**
 * Create a fake OpenCode client.
 *
 * @param {object} [options]
 * @param {string} [options.directory] served directory (path.get value)
 * @param {string} [options.configDir]
 * @param {object[]} [options.sessions] initial `Session` rows
 * @param {object} [options.statuses] initial status map
 */
export function createFakeOpenCode({
  directory = '/tmp/oc',
  configDir = '/tmp/oc-config',
  sessions = [],
  statuses = {},
  version = '1.19.6',
  providers = {
    providers: [
      {
        id: 'fake',
        name: 'Fake',
        models: {
          'fake-model': { id: 'fake-model', name: 'Fake Model', providerID: 'fake' },
          'other-model': { id: 'other-model', name: 'Other Model', providerID: 'fake' },
        },
      },
      { id: 'empty', name: 'Empty', models: {} },
    ],
    default: { fake: 'fake-model' },
  },
  agents = [{ name: 'build', mode: 'primary' }, { name: 'plan', mode: 'primary' }],
} = {}) {
  const state = {
    directory,
    configDir,
    version,
    providers,
    config: {},
    agents,
    sessions: new Map(),
    messages: new Map(),
    statuses: { ...statuses },
    promptCalls: [],
    abortCalls: [],
    forkCalls: [],
    replyCalls: [],
    createCalls: [],
    tupleMode: false,
    errors: {},
    abortResult: true,
    health: { ok: true, version },
  }
  for (const session of sessions) {
    state.sessions.set(session.id, session)
    state.messages.set(session.id, [])
  }

  function fail(method) {
    const error = state.errors[method]
    if (!error) return
    if (typeof error === 'function') throw error()
    throw error
  }

  function wrap(value) {
    return state.tupleMode ? { data: value, request: {}, response: { status: 200 } } : value
  }

  const client = {
    path: {
      async get() {
        fail('path.get')
        return wrap({ home: '/tmp', config: configDir, directory, worktree: directory, state: '/tmp' })
      },
    },
    session: {
      async list() {
        fail('session.list')
        return wrap([...state.sessions.values()])
      },
      async status() {
        fail('session.status')
        return wrap({ ...state.statuses })
      },
      async messages({ path }) {
        fail('session.messages')
        if (!state.messages.has(path.id)) {
          const error = new Error('not found')
          error.status = 404
          throw error
        }
        return wrap(state.messages.get(path.id))
      },
      async create({ body } = {}) {
        fail('session.create')
        state.createCalls.push(body)
        const id = `ses_created_${state.createCalls.length}`
        const session = { id, directory, title: '', time: { created: 1, updated: 1 } }
        state.sessions.set(id, session)
        state.messages.set(id, [])
        return wrap(session)
      },
      async promptAsync(call) {
        fail('session.promptAsync')
        state.promptCalls.push(call)
        return wrap({})
      },
      async abort({ path }) {
        fail('session.abort')
        state.abortCalls.push(path.id)
        return wrap(state.abortResult)
      },
      async fork(call) {
        fail('session.fork')
        state.forkCalls.push(call)
        const id = `ses_fork_${state.forkCalls.length}`
        const session = { id, directory, title: '', time: { created: 1, updated: 1 } }
        state.sessions.set(id, session)
        state.messages.set(id, [])
        return wrap(session)
      },
    },
    config: {
      async providers() {
        fail('config.providers')
        return wrap(state.providers)
      },
      async get() {
        fail('config.get')
        return wrap(state.config)
      },
    },
    app: {
      async agents() {
        fail('app.agents')
        return wrap(state.agents)
      },
    },
    async postSessionIdPermissionsPermissionId(call) {
      fail('permission.reply')
      state.replyCalls.push(call)
      return wrap(true)
    },
  }

  function setMessages(sessionId, rows) {
    state.messages.set(sessionId, rows)
  }

  function appendMessage(sessionId, info, parts = []) {
    const rows = state.messages.get(sessionId) ?? []
    rows.push({ info, parts })
    state.messages.set(sessionId, rows)
    return rows
  }

  function addSession(session, rows = []) {
    state.sessions.set(session.id, session)
    state.messages.set(session.id, rows)
    return session
  }

  return { client, state, setMessages, appendMessage, addSession }
}

/** A JSON-RPC transport client stand-in that records notifications. */
export function createTransportClient() {
  const notifications = []
  const listeners = []
  return {
    notifications,
    signal: new AbortController().signal,
    cleanups: new Set(),
    notify(method, params, onWrite) {
      notifications.push({ method, params })
      for (const listener of listeners) listener(method, params)
      onWrite?.(process.hrtime.bigint())
    },
    onNotify(listener) {
      listeners.push(listener)
    },
    take(method) {
      const matches = notifications.filter(entry => entry.method === method)
      for (const match of matches) notifications.splice(notifications.indexOf(match), 1)
      return matches.map(entry => entry.params)
    },
    clear() {
      notifications.length = 0
    },
  }
}
