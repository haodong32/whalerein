/**
 * Shared unit-test harness: a real app-server instance wired to the in-memory
 * fake OpenCode client, without opening a transport socket.
 */

import { join } from 'node:path'

import { createAppServer } from '../src/server.js'
import {
  createFakeOpenCode, createFixture, createTransportClient, message, textPart,
} from './fake-opencode.js'

export { message, textPart }

export async function createHarness({ fake: fakeOptions = {}, server: serverOptions = {} } = {}) {
  const fixture = await createFixture()
  const fake = createFakeOpenCode({
    directory: fixture.directory,
    configDir: fixture.configDir,
    ...fakeOptions,
  })
  const server = await createAppServer({
    input: {
      client: fake.client,
      directory: fixture.directory,
      serverUrl: 'http://127.0.0.1:9/',
    },
    options: {
      transport: false,
      productVersion: '1.19.6',
      env: { XDG_CONFIG_HOME: join(fixture.root, 'config') },
      ...serverOptions,
    },
  })
  const client = createTransportClient()
  const event = (type, properties) => server.hooks.event({ event: { type, properties } })
  const tick = () => new Promise(resolve => setTimeout(resolve, 0))
  return { fixture, fake, server, client, event, tick }
}

export function sessionRow(id, overrides = {}) {
  return {
    id,
    directory: overrides.directory ?? '/tmp/oc',
    title: overrides.title ?? '',
    time: { created: 1, updated: overrides.updated ?? 1 },
    ...overrides,
  }
}

export function addSession(fake, id, rows = [], overrides = {}) {
  const session = sessionRow(id, overrides)
  fake.addSession(session, rows)
  return session
}

export function userRow(id, sessionId = 'ses_1', text = 'hi') {
  return {
    info: message(id, sessionId, 'user'),
    parts: [textPart(`${id}-p`, sessionId, id, text)],
  }
}

export function assistantRow(id, sessionId = 'ses_1', overrides = {}) {
  return {
    info: message(id, sessionId, 'assistant', {
      parentID: overrides.parentID ?? 'user-1',
      finish: overrides.finish ?? 'stop',
      time: { created: 2, completed: 3 },
      ...overrides,
    }),
    parts: [textPart(`${id}-p`, sessionId, id, overrides.text ?? 'done')],
  }
}
