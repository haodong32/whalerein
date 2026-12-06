import assert from 'node:assert/strict'
import { once } from 'node:events'
import { mkdir, mkdtemp, readdir, rm, writeFile } from 'node:fs/promises'
import { createConnection } from 'node:net'
import { join } from 'node:path'
import { createInterface } from 'node:readline'
import { test } from 'node:test'
import { setTimeout as delay } from 'node:timers/promises'
import { apply, inject, name } from '../index.js'

const POSIX = { skip: process.platform === 'win32' ? 'Private Unix sockets' : false }

async function cordisFixture(t, services = {}) {
  const dir = await mkdtemp('/tmp/dsh-as-plugin-')
  t.after(() => rm(dir, { recursive: true, force: true }))
  const home = join(dir, 'home')
  const profile = join(home, 'profiles', 'web')
  const runtime = join(dir, 'run')
  const installAnchor = join(dir, 'dsh-package.json')
  await mkdir(profile, { recursive: true })
  await writeFile(installAnchor, JSON.stringify({ name: '@deepseek-ai/dsh', version: '0.2.2-rc.1' }))
  const env = process.env.DSH_APP_SERVER_RUN_DIR
  process.env.DSH_APP_SERVER_RUN_DIR = runtime
  const callbacks = new Map()
  let dispose
  const context = {
    effect(register) { dispose = register() },
    on(event, callback, options) { callbacks.set(event, { callback, options }) },
    get(key) { return key === 'profileContext' ? { name: 'web', dir: profile, home, installAnchor } : services[key] },
  }
  t.after(async () => {
    if (env === undefined) delete process.env.DSH_APP_SERVER_RUN_DIR
    else process.env.DSH_APP_SERVER_RUN_DIR = env
    await dispose?.()
  })
  return { context, runtime, callbacks, start: config => apply(context, config), dispose: () => dispose() }
}

async function initialize(runtime) {
  const [filename] = await readdir(runtime)
  const socket = createConnection(join(runtime, filename))
  try {
    await once(socket, 'connect')
    socket.write(JSON.stringify({
      jsonrpc: '2.0', id: 1, method: 'initialize',
      params: { client: { name: 'test', version: '1' }, protocol_version: 1 },
    }) + '\n')
    const lines = createInterface({ input: socket })
    for await (const line of lines) return JSON.parse(line).result
  } finally {
    socket.destroy()
  }
}

test('mounts the plugin using the profile context and advertises only verified services', POSIX, async t => {
  assert.equal(name, 'dsh-app-server')
  assert.deepEqual(inject, ['profileContext'])
  const app = await cordisFixture(t, {
    approval: { request() {} },
    attachments: { readImage() {}, readFileStream() {} },
  })
  const starting = app.start()
  assert.deepEqual(app.callbacks.get('approval/request').options, { global: true, prepend: true })
  await starting
  const identity = await initialize(app.runtime)
  assert.equal(identity.profile, 'web')
  assert.equal(identity.dsh_version, '0.2.2-rc.1')
  assert.equal(identity.features.attachments, true)
  for (const method of ['attachment.open', 'approval.subscribe', 'approval.decide']) {
    assert.ok(identity.capabilities.includes(method))
  }
  assert.equal(identity.capabilities.includes('queue'), false)
  await app.dispose()
  assert.deepEqual(await readdir(app.runtime), [])
})

test('waits for Cordis startup and disposes a deferred launch', POSIX, async t => {
  let ready
  let cancelled = false
  const app = await cordisFixture(t, {
    appReady: { onReady(callback) { ready = callback; return () => { cancelled = true } } },
  })
  app.start()
  await assert.rejects(readdir(app.runtime), { code: 'ENOENT' })
  await app.dispose()
  assert.equal(cancelled, true)
  ready()
  await delay(10)
  await assert.rejects(readdir(app.runtime), { code: 'ENOENT' })
})

test('delegates to the local approval chain without an App Server claim', POSIX, async t => {
  const app = await cordisFixture(t, { approval: { request() {} } })
  assert.throws(() => app.start({ approvalMode: 'invalid' }), RangeError)
  await app.start({ approvalMode: 'delegate' })
  assert.equal(app.callbacks.has('approval/request'), false)
  const identity = await initialize(app.runtime)
  assert.ok(identity.capabilities.every(name => !name.startsWith('approval')))
})
