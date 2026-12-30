/**
 * In-memory fake of the OpenCode v2 plugin context (`setup(ctx)`) used by unit
 * tests.
 */

import { mkdir, mkdtemp, realpath } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

export function userMessage(id, text = 'hi', overrides = {}) {
  return {
    id,
    type: 'user',
    text,
    time: { created: 1_700_000_000_000 },
    ...overrides,
  }
}

export function assistantMessage(id, overrides = {}) {
  const { text = 'done', content, ...rest } = overrides
  return {
    id,
    type: 'assistant',
    agent: 'build',
    model: { providerID: 'fake', id: 'fake-model' },
    content: content ?? (text ? [{ type: 'text', text }] : []),
    finish: 'stop',
    time: { created: 1_700_000_000_002, completed: 1_700_000_000_003 },
    ...rest,
  }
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
 * Create a fake OpenCode v2 plugin context (`ctx`).
 */
export function createFakeOpenCode({
  directory = '/tmp/oc',
  configDir = '/tmp/oc-config',
  sessions = [],
  version = '2.7.0',
  models = [
    { id: 'fake-model', modelID: 'fake-model', providerID: 'fake', name: 'Fake Model' },
    { id: 'other-model', modelID: 'other-model', providerID: 'fake', name: 'Other Model' },
  ],
  providers = [
    { id: 'fake', name: 'Fake' },
    { id: 'empty', name: 'Empty' },
  ],
  defaultModel = { id: 'fake-model', providerID: 'fake' },
  agents = [{ id: 'build', name: 'Build', mode: 'primary' }, { id: 'plan', name: 'Plan', mode: 'primary' }],
  commands = [],
  skills = [],
} = {}) {
  const state = {
    directory,
    configDir,
    version,
    models,
    providers,
    defaultModel,
    agents,
    commands,
    skills,
    sessions: new Map(),
    messages: new Map(),
    permissions: new Map(),
    promptCalls: [],
    interruptCalls: [],
    switchModelCalls: [],
    switchAgentCalls: [],
    replyCalls: [],
    createCalls: [],
    errors: {},
    eventQueue: [],
    eventWaiters: [],
    eventsClosed: false,
  }
  for (const session of sessions) {
    state.sessions.set(session.id, session)
    state.messages.set(session.id, [])
    state.permissions.set(session.id, [])
  }

  function fail(method) {
    const error = state.errors[method]
    if (!error) return
    if (typeof error === 'function') throw error()
    throw error
  }

  function notFound(label) {
    const error = new Error(`${label} not found`)
    error.status = 404
    return error
  }

  function pushEvent(event) {
    if (state.eventsClosed) return
    if (state.eventWaiters.length > 0) {
      state.eventWaiters.shift()({ value: event, done: false })
    } else {
      state.eventQueue.push(event)
    }
  }

  function closeEvents() {
    state.eventsClosed = true
    while (state.eventWaiters.length > 0) {
      state.eventWaiters.shift()({ value: undefined, done: true })
    }
  }

  const ctx = {
    app: { name: 'cli', version, channel: 'latest' },
    location: {
      directory,
      project: { id: 'proj_fake', directory, canonical: directory },
    },
    session: {
      async list() {
        fail('session.list')
        return { data: [...state.sessions.values()], cursor: { previous: null, next: null } }
      },
      async get({ sessionID }) {
        fail('session.get')
        const session = state.sessions.get(sessionID)
        if (!session) throw notFound(`Session ${sessionID}`)
        return session
      },
      async context({ sessionID }) {
        fail('session.context')
        if (!state.messages.has(sessionID)) throw notFound(`Session ${sessionID}`)
        return state.messages.get(sessionID)
      },
      async create(body = {}) {
        fail('session.create')
        state.createCalls.push(body)
        const id = `ses_${state.directory.replace(/[^a-z0-9]/gi, '_')}_${state.createCalls.length}`
        const session = {
          id,
          projectID: 'proj_fake',
          title: body.title ?? '',
          cost: 0,
          tokens: { input: 0, output: 0, reasoning: 0, cache: { read: 0, write: 0 } },
          time: { created: 1, updated: 1 },
          location: { directory },
        }
        state.sessions.set(id, session)
        state.messages.set(id, [])
        state.permissions.set(id, [])
        return session
      },
      async prompt(call) {
        fail('session.prompt')
        state.promptCalls.push(call)
        const id = call.id ?? `msg_prompt_${state.promptCalls.length}`
        return {
          id,
          sessionID: call.sessionID,
          time: { created: Date.now() },
          type: 'user',
          payload: { text: call.text },
          delivery: 'queue',
        }
      },
      async interrupt({ sessionID }) {
        fail('session.interrupt')
        state.interruptCalls.push(sessionID)
        return undefined
      },
      async switchModel({ sessionID, model }) {
        fail('session.switchModel')
        state.switchModelCalls.push({ sessionID, model })
        const session = state.sessions.get(sessionID)
        if (!session) throw notFound(`Session ${sessionID}`)
        session.model = { providerID: model.providerID, id: model.id }
        return undefined
      },
      async switchAgent({ sessionID, agent }) {
        fail('session.switchAgent')
        state.switchAgentCalls.push({ sessionID, agent })
        const session = state.sessions.get(sessionID)
        if (!session) throw notFound(`Session ${sessionID}`)
        session.agent = agent
        return undefined
      },
    },
    permission: {
      async list({ sessionID }) {
        fail('permission.list')
        return state.permissions.get(sessionID) ?? []
      },
      async reply(call) {
        fail('permission.reply')
        state.replyCalls.push(call)
        return undefined
      },
    },
    model: {
      async list() {
        fail('model.list')
        return { location: { directory }, data: state.models }
      },
      async default() {
        fail('model.default')
        return { location: { directory }, data: state.defaultModel }
      },
    },
    provider: {
      async list() {
        fail('provider.list')
        return { location: { directory }, data: state.providers }
      },
    },
    agent: {
      async list() {
        fail('agent.list')
        return { location: { directory }, data: state.agents }
      },
    },
    command: {
      async list() {
        fail('command.list')
        return { location: { directory }, data: state.commands }
      },
    },
    skill: {
      async list() {
        fail('skill.list')
        return { location: { directory }, data: state.skills }
      },
    },
    event: {
      async subscribe() {
        fail('event.subscribe')
        return {
          [Symbol.asyncIterator]() {
            return {
              next() {
                if (state.eventQueue.length > 0) {
                  return Promise.resolve({ value: state.eventQueue.shift(), done: false })
                }
                if (state.eventsClosed) {
                  return Promise.resolve({ value: undefined, done: true })
                }
                return new Promise(resolve => { state.eventWaiters.push(resolve) })
              },
              return() {
                closeEvents()
                return Promise.resolve({ value: undefined, done: true })
              },
            }
          },
        }
      },
    },
  }

  function setMessages(sessionId, rows) {
    state.messages.set(sessionId, rows)
  }

  function appendMessage(sessionId, msg) {
    const rows = state.messages.get(sessionId) ?? []
    rows.push(msg)
    state.messages.set(sessionId, rows)
    return rows
  }

  function addSession(session, rows = []) {
    state.sessions.set(session.id, session)
    state.messages.set(session.id, rows)
    state.permissions.set(session.id, [])
    return session
  }

  return { ctx, state, setMessages, appendMessage, addSession, pushEvent, closeEvents }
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
