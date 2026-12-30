import assert from 'node:assert/strict'
import { mkdir, mkdtemp, realpath, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { test } from 'node:test'

import { configDirectory, createIdentity, sanitizeProfile } from '../src/identity.js'
import { createFixture } from './fake-opencode.js'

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

test('creates the derived identity from the served directory and OpenCode v2 version', async () => {
  const fixture = await createFixture()
  const identity = await createIdentity({
    directory: fixture.directory,
    version: '2.7.0',
    env: { XDG_CONFIG_HOME: join(fixture.root, 'config') },
  })
  assert.equal(identity.profile, 'project')
  assert.match(identity.profile_id, /^[a-f0-9]{64}$/)
  assert.equal(identity.profile_dir, fixture.directory)
  assert.equal(identity.home_dir, fixture.configDir)
  assert.match(identity.incarnation_id, /^[a-f0-9]{32}$/)
  assert.equal(identity.product_version, '2.7.0')
  assert.equal(identity.pid, process.pid)
})

test('accepts an explicit config dir and rejects v1 or missing installations', async () => {
  const fixture = await createFixture()
  const identity = await createIdentity({
    directory: fixture.directory,
    version: '2.0.0',
    configDir: fixture.configDir,
  })
  assert.equal(identity.home_dir, fixture.configDir)
  await assert.rejects(
    createIdentity({ directory: fixture.directory, version: '1.19.6', configDir: fixture.configDir }),
    /2\.0\.0/,
  )
  await assert.rejects(
    createIdentity({ directory: fixture.directory, version: undefined, configDir: fixture.configDir }),
    /2\.0\.0/,
  )
  await assert.rejects(createIdentity({ configDir: fixture.configDir }), /served directory/)
  await assert.rejects(
    createIdentity({ directory: join(fixture.root, 'missing'), version: '2.7.0', configDir: fixture.configDir }),
    /served directory to exist/,
  )
})

test('derived identity never writes a profile-id file and preserves profile_id across restarts', async () => {
  const fixture = await createFixture()
  const identityEnv = { XDG_CONFIG_HOME: join(fixture.root, 'config') }
  const first = await createIdentity({ directory: fixture.directory, version: '2.7.0', env: identityEnv })
  const { access } = await import('node:fs/promises')
  await assert.rejects(access(join(fixture.directory, 'run', 'profile-id')))
  const again = await createIdentity({ directory: fixture.directory, version: '2.7.0', env: identityEnv })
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
  const identity = await createIdentity({
    directory,
    version: '2.7.0',
    env: { XDG_CONFIG_HOME: join(root, 'xdg') },
  })
  assert.equal(identity.home_dir, configDir)
})
