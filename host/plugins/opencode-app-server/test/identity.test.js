import assert from 'node:assert/strict'
import { mkdir, mkdtemp, realpath, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { test } from 'node:test'

import {
  configDirectory, createIdentity, detectServerVersion, sanitizeProfile,
} from '../src/identity.js'
import { createFakeOpenCode, createFixture } from './fake-opencode.js'

function healthResponse(body, { ok = true } = {}) {
  return { ok, json: async () => body }
}

test('sanitizes the workspace display profile', () => {
  assert.equal(sanitizeProfile('whalerein'), 'whalerein')
  assert.equal(sanitizeProfile('my app (v2)'), 'my-app--v2-')
  assert.equal(sanitizeProfile('.hidden_repo-1'), '.hidden_repo-1')
  assert.equal(sanitizeProfile(''), 'root')
  assert.equal(sanitizeProfile(undefined), 'root')
  assert.equal(sanitizeProfile('x'.repeat(100)).length, 64)
  assert.equal(sanitizeProfile('\u{1F600}'), '--')
  assert.equal(sanitizeProfile('   '), '---')
})

test('resolves the OpenCode config directory from XDG or home', () => {
  assert.equal(configDirectory({ env: { XDG_CONFIG_HOME: '/cfg' }, home: '/home/u' }), '/cfg/opencode')
  assert.equal(configDirectory({ env: { XDG_CONFIG_HOME: '/cfg/' }, home: '/home/u' }), '/cfg/opencode')
  assert.equal(configDirectory({ env: {}, home: '/home/u' }), '/home/u/.config/opencode')
  assert.equal(configDirectory({ env: { HOME: '/home/env' } }), '/home/env/.config/opencode')
  assert.throws(() => configDirectory({ env: {}, home: '' }), /configuration directory/)
  assert.throws(() => configDirectory({ env: {} }), /configuration directory/)
})

test('detects and gates the OpenCode version from the loopback health probe', async () => {
  const seen = []
  const fetchImpl = async url => {
    seen.push(String(url))
    return healthResponse({ healthy: true, version: '1.19.6' })
  }
  assert.equal(await detectServerVersion(new URL('http://127.0.0.1:4321/'), fetchImpl), '1.19.6')
  assert.equal(await detectServerVersion('http://127.0.0.1:4321', fetchImpl), '1.19.6')
  assert.equal(seen[0], 'http://127.0.0.1:4321/global/health')
  await assert.rejects(detectServerVersion('http://127.0.0.1:1/', async () => healthResponse({ version: '1.19.5' })), /1\.19\.6/)
  await assert.rejects(detectServerVersion('http://127.0.0.1:1/', async () => healthResponse({}, { ok: false })), /1\.19\.6/)
  await assert.rejects(detectServerVersion('http://127.0.0.1:1/', async () => { throw new Error('offline') }), /1\.19\.6/)
  await assert.rejects(detectServerVersion('not a url', async () => healthResponse({ version: '1.19.6' })), /1\.19\.6/)
  await assert.rejects(detectServerVersion('http://127.0.0.1:1/', async () => ({ ok: true, json: async () => { throw new Error('bad') } })), /1\.19\.6/)
  await assert.rejects(detectServerVersion('http://127.0.0.1:1/', null), /1\.19\.6/)
  await assert.rejects(detectServerVersion('http://127.0.0.1:1/', async () => null), /1\.19\.6/)
  await assert.rejects(detectServerVersion('http://127.0.0.1:1/', async () => healthResponse({ version: 'garbage' })), /1\.19\.6/)
  assert.equal(await detectServerVersion('http://127.0.0.1:1/', async () => healthResponse({ version: '1.20.0' })), '1.20.0')
  assert.equal(await detectServerVersion('http://127.0.0.1:1/', async () => healthResponse({ version: 'v1.19.6' })), 'v1.19.6')
})

test('creates the derived identity from the served directory and config dir', async () => {
  const fixture = await createFixture()
  const fake = createFakeOpenCode({ directory: fixture.directory, configDir: fixture.configDir })
  const identity = await createIdentity({
    directory: fixture.directory,
    version: '1.19.6',
    env: { XDG_CONFIG_HOME: join(fixture.root, 'config') },
  })
  assert.equal(identity.profile, 'project')
  assert.match(identity.profile_id, /^[a-f0-9]{64}$/)
  assert.equal(identity.profile_dir, fixture.directory)
  assert.equal(identity.home_dir, fixture.configDir)
  assert.match(identity.incarnation_id, /^[a-f0-9]{32}$/)
  assert.equal(identity.product_version, '1.19.6')
  assert.equal(identity.pid, process.pid)
})

test('falls back to the XDG config directory and probes the version', async () => {
  const fixture = await createFixture()
  const failingPathClient = { path: { async get() { throw new Error('unavailable') } } }
  const identity = await createIdentity({
    client: failingPathClient,
    directory: fixture.directory,
    serverUrl: 'http://127.0.0.1:1/',
    env: { XDG_CONFIG_HOME: fixture.configDir.replace(/\/opencode$/, '') },
    fetchImpl: async () => healthResponse({ version: '1.19.6' }),
  })
  assert.equal(identity.home_dir, fixture.configDir)
  assert.equal(identity.product_version, '1.19.6')
})

test('accepts an explicit config dir and rejects old or missing installations', async () => {
  const fixture = await createFixture()
  const fake = createFakeOpenCode({ directory: fixture.directory, configDir: fixture.configDir })
  const identity = await createIdentity({
    directory: fixture.directory,
    version: '1.19.6',
    configDir: fixture.configDir,
  })
  assert.equal(identity.home_dir, fixture.configDir)
  await assert.rejects(
    createIdentity({ directory: fixture.directory, version: '1.18.0', configDir: fixture.configDir }),
    /1\.19\.6/,
  )
  await assert.rejects(
    createIdentity({ directory: fixture.directory, serverUrl: 'http://127.0.0.1:1/', fetchImpl: async () => healthResponse({ version: '1.0.0' }), configDir: fixture.configDir }),
    /1\.19\.6/,
  )
  await assert.rejects(createIdentity({ configDir: fixture.configDir }), /served directory/)
  await assert.rejects(
    createIdentity({ directory: join(fixture.root, 'missing'), version: '1.19.6', configDir: fixture.configDir }),
    /served directory to exist/,
  )
})

test('never calls instance-scoped native APIs while resolving the identity', async () => {
  // Verified OpenCode 1.19.6 deadlock: `server()` runs inside instance creation,
  // so `client.path.get()` from the plugin waits for the instance that is
  // waiting for the plugin. The identity therefore resolves the documented XDG
  // config directory without any native call.
  const fixture = await createFixture()
  let pathCalls = 0
  const hostileClient = {
    path: {
      async get() {
        pathCalls += 1
        throw new Error('instance-scoped call during plugin bootstrap')
      },
    },
    session: {},
  }
  const identity = await createIdentity({
    client: hostileClient,
    directory: fixture.directory,
    version: '1.19.6',
    env: { XDG_CONFIG_HOME: fixture.configDir.replace(/\/opencode$/, '') },
  })
  assert.equal(identity.home_dir, fixture.configDir)
  assert.equal(pathCalls, 0)
})

test('derived identity never writes a profile-id file', async () => {
  const fixture = await createFixture()
  const fake = createFakeOpenCode({ directory: fixture.directory, configDir: fixture.configDir })
  const identityEnv = { XDG_CONFIG_HOME: join(fixture.root, 'config') }
  await createIdentity({ directory: fixture.directory, version: '1.19.6', env: identityEnv })
  const { access } = await import('node:fs/promises')
  await assert.rejects(access(join(fixture.directory, 'run', 'profile-id')))
  // A second identity for the same directory keeps the profile id but a fresh
  // incarnation, so pairing survives restarts.
  const again = await createIdentity({ directory: fixture.directory, version: '1.19.6', env: identityEnv })
  const first = await createIdentity({ directory: fixture.directory, version: '1.19.6', env: identityEnv })
  assert.equal(again.profile_id, first.profile_id)
  assert.notEqual(again.incarnation_id, first.incarnation_id)
})

test('resolves a config dir that only exists after being created', async () => {
  const root = await realpath(await mkdtemp(join(tmpdir(), 'whalerein-oc-identity-')))
  const directory = join(root, 'project')
  const configDir = join(root, 'xdg', 'opencode')
  await mkdir(directory, { recursive: true })
  await mkdir(configDir, { recursive: true })
  await writeFile(join(configDir, 'marker'), '')
  const fake = createFakeOpenCode({ directory, configDir })
  const identity = await createIdentity({
    directory,
    version: '1.19.6',
    env: { XDG_CONFIG_HOME: join(root, 'xdg') },
  })
  assert.equal(identity.home_dir, configDir)
})
