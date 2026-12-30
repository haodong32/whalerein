/**
 * Shared unit-test harness: a real app-server instance wired to the in-memory
 * fake OpenCode v2 context, without opening a transport socket.
 */

import { join } from 'node:path'

import { createAppServer } from '../src/server.js'
import {
  assistantMessage, createFakeOpenCode, createFixture, createTransportClient, userMessage,
} from './fake-opencode.js'

export { assistantMessage, userMessage }

export async function createHarness({ fake: fakeOptions = {}, server: serverOptions = {} } = {}) {
  const fixture = await createFixture()
  const fake = createFakeOpenCode({
    directory: fixture.directory,
    configDir: fixture.configDir,
    ...fakeOptions,
  })
  const server = await createAppServer({
    ctx: fake.ctx,
    options: {
      transport: false,
      subscribeEvents: false,
      env: { XDG_CONFIG_HOME: join(fixture.root, 'config') },
      ...serverOptions,
    },
  })
  const client = createTransportClient()
  const event = (type, data) => server.handleEvent({ type, data })
  const tick = () => new Promise(resolve => setTimeout(resolve, 0))
  return { fixture, fake, server, client, event, tick }
}

export function sessionRow(id, overrides = {}) {
  const { updated, busy, idle, archived, directory, ...rest } = overrides
  const time = {
    created: 1,
    updated: updated ?? 1,
    ...(busy === undefined ? {} : { busy }),
    ...(idle === undefined ? {} : { idle }),
    ...(archived === undefined ? {} : { archived }),
  }
  return {
    id,
    projectID: 'proj_fake',
    title: overrides.title ?? '',
    cost: 0,
    tokens: { input: 0, output: 0, reasoning: 0, cache: { read: 0, write: 0 } },
    time,
    location: { directory: directory ?? '/tmp/oc' },
    ...rest,
  }
}

export function addSession(fake, id, rows = [], overrides = {}) {
  const session = sessionRow(id, overrides)
  fake.addSession(session, rows)
  return session
}

export function userRow(id, text = 'hi', overrides = {}) {
  return userMessage(id, text, overrides)
}

export function assistantRow(id, overrides = {}) {
  return assistantMessage(id, overrides)
}
