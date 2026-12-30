import assert from 'node:assert/strict'
import { mkdir, mkdtemp, realpath, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { test } from 'node:test'

import { configDirectory, createIdentity, DEFAULT_PROFILE } from '../src/identity.js'
import { createFixture } from './fake-opencode.js'

test('resolves the OpenCode config directory from XDG or home', () => {
  assert.equal(configDirectory({ env: { XDG_CONFIG_HOME: '/cfg' }, home: '/home/u' }), '/cfg/opencode')
  assert.equal(configDirectory({ env: { XDG_CONFIG_HOME: '/cfg/' }, home: '/home/u' }), '/cfg/opencode')
  assert.equal(configDirectory({ env: {}, home: '/home/u' }), '/home/u/.config/opencode')
  assert.equal(configDirectory({ env: { HOME: '/home/env' } }), '/home/env/.config/opencode')
  assert.throws(() => configDirectory({ env: {}, home: '' }), /configuration directory/)
  assert.throws(() => configDirectory({ env: {} }), /configuration directory/)
})

test('creates the installation-wide Local identity from the OpenCode config directory', async () => {
  const fixture = await createFixture()
  const identity = await createIdentity({
    version: '2.7.0',
    env: { XDG_CONFIG_HOME: join(fixture.root, 'config') },
  })
  assert.equal(identity.profile, DEFAULT_PROFILE)
  assert.equal(identity.profile, 'Local')
  assert.match(identity.profile_id, /^[a-f0-9]{64}$/)
  assert.equal(identity.profile_dir, fixture.configDir)
  assert.equal(identity.home_dir, fixture.configDir)
  assert.match(identity.incarnation_id, /^[a-f0-9]{32}$/)
  assert.equal(identity.product_version, '2.7.0')
  assert.equal(identity.pid, process.pid)
})

test('accepts an explicit config dir and rejects v1 or missing versions', async () => {
  const fixture = await createFixture()
  const identity = await createIdentity({
    version: '2.0.0',
    configDir: fixture.configDir,
  })
  assert.equal(identity.home_dir, fixture.configDir)
  await assert.rejects(
    createIdentity({ version: '1.19.6', configDir: fixture.configDir }),
    /2\.0\.0/,
  )
  await assert.rejects(
    createIdentity({ version: undefined, configDir: fixture.configDir }),
    /2\.0\.0/,
  )
})

test('derived identity never writes a profile-id file and preserves profile_id across restarts', async () => {
  const fixture = await createFixture()
  const identityEnv = { XDG_CONFIG_HOME: join(fixture.root, 'config') }
  const first = await createIdentity({ version: '2.7.0', env: identityEnv })
  const { access } = await import('node:fs/promises')
  await assert.rejects(access(join(fixture.configDir, 'run', 'profile-id')))
  const again = await createIdentity({ version: '2.7.0', env: identityEnv })
  assert.equal(again.profile_id, first.profile_id)
  assert.notEqual(again.incarnation_id, first.incarnation_id)
})

test('handles a non-existent config dir gracefully without throwing', async () => {
  const root = await realpath(await mkdtemp(join(tmpdir(), 'whalerein-oc-identity-')))
  const configDir = join(root, 'xdg', 'opencode')
  const identity = await createIdentity({
    version: '2.7.0',
    configDir,
  })
  assert.equal(identity.home_dir, configDir)
  await mkdir(configDir, { recursive: true })
  await writeFile(join(configDir, 'marker'), '')
  const existing = await createIdentity({ version: '2.7.0', env: { XDG_CONFIG_HOME: join(root, 'xdg') } })
  assert.equal(existing.home_dir, configDir)
})
