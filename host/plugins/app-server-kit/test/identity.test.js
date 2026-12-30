import assert from 'node:assert/strict'
import { chmod, mkdir, mkdtemp, readFile, readdir, realpath, rm, symlink, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { test } from 'node:test'

import {
  assertMinimumVersion,
  compareVersions,
  createIdentity,
  defineProduct,
  loadDurableProfileId,
  parseVersion,
  profileHash,
} from '../index.js'

const product = defineProduct({
  product: 'test',
  displayName: 'Test',
  projection: 'whalerein/app-server/v1',
  serverVersion: '0.1.0',
})

async function profile(t) {
  const root = await mkdtemp(join(tmpdir(), 'app-server-kit-identity-'))
  t.after(() => rm(root, { recursive: true, force: true }))
  const directory = join(root, 'profile')
  await mkdir(directory)
  return { root, directory }
}

test('concurrent launches publish one durable profile ID and independent incarnations', async t => {
  const { root, directory } = await profile(t)
  const identities = await Promise.all(Array.from({ length: 24 }, () =>
    createIdentity({ product, profileContext: { name: 'profile', dir: directory, home: root } })))
  const ids = new Set(identities.map(value => value.profile_id))
  assert.equal(ids.size, 1)
  assert.equal((await readFile(join(directory, 'run', 'profile-id'), 'utf8')).trim(), identities[0].profile_id)
  assert.equal(new Set(identities.map(value => value.incarnation_id)).size, identities.length)
  assert.equal(await loadDurableProfileId(directory), identities[0].profile_id)
  assert.equal(identities[0].pid, process.pid)
  assert.equal(identities[0].home_dir, await realpath(root))
  assert.equal(identities[0].profile, 'profile')
  assert.equal(identities[0].profile_dir, await realpath(directory))
  assert.equal(identities[0].product_version, undefined)
})

test('merges the detected product version and enforces an optional minimum', async t => {
  const { root, directory } = await profile(t)
  const identity = await createIdentity({
    product,
    profileContext: { name: 'profile', dir: directory, home: root },
    describeVersion: '0.3.1',
    minimumVersion: '0.3.0',
  })
  assert.equal(identity.product_version, '0.3.1')
  assert.equal(identity.profile_dir, await realpath(directory))
  await assert.rejects(createIdentity({
    product,
    profileContext: { name: 'profile', dir: directory, home: root },
    describeVersion: '0.2.9',
    minimumVersion: '0.3.0',
  }), /0\.3\.0/)
})

test('falls back to the canonical profile hash on a read-only profile', {
  skip: process.platform === 'win32' || process.getuid?.() === 0 ? 'Requires POSIX permission checks as a normal user' : false,
}, async t => {
  const { root, directory } = await profile(t)
  const linked = join(root, 'linked')
  await symlink(directory, linked)
  await chmod(directory, 0o500)
  try {
    assert.equal(await loadDurableProfileId(linked), profileHash(await realpath(directory)))
  } finally {
    await chmod(directory, 0o700)
  }
})

test('rejects corrupted profile identity and missing profile contexts', async t => {
  const { root, directory } = await profile(t)
  await mkdir(join(directory, 'run'))
  await writeFile(join(directory, 'run', 'profile-id'), 'corrupted')
  await assert.rejects(loadDurableProfileId(directory), /Invalid app-server profile ID/)
  await assert.rejects(loadDurableProfileId(directory, { fallbackToHash: false }), /Invalid app-server profile ID/)
  await assert.rejects(createIdentity({ product, profileContext: {}, describeVersion: '1.0.0' }), /requires a profile context/)
  await assert.rejects(createIdentity({ product, profileContext: { dir: directory, home: root } }), /requires a profile context/)
})

test('supports a product-specific profile ID file and validator', async t => {
  const { root, directory } = await profile(t)
  const custom = defineProduct({
    product: 'custom',
    displayName: 'Custom',
    projection: 'whalerein/app-server/v1',
    serverVersion: '0.1.0',
    profileId: { file: 'state/id', validate: /^[a-z0-9]{8,64}$/ },
  })
  const identity = await createIdentity({ product: custom, profileContext: { name: 'p', dir: directory, home: root } })
  assert.equal(await readFile(join(directory, 'state', 'id'), 'utf8').then(value => value.trim()), identity.profile_id)
  // A function validator that rejects surfaces as an invalid ID.
  await writeFile(join(directory, 'state', 'id'), 'UPPER')
  await assert.rejects(loadDurableProfileId(directory, {
    file: 'state/id', validate: /^[a-z0-9]+$/,
  }), /Invalid app-server profile ID/)
  await assert.rejects(loadDurableProfileId(directory, {
    file: 'state/id', validate: () => false,
  }), /Invalid app-server profile ID/)
  assert.equal(await loadDurableProfileId(directory, {
    file: 'state/id', validate: value => `id-${value}`,
  }), 'id-UPPER')
})

test('derives a stable workspace profile ID without creating a durable file', async t => {
  const { root, directory } = await profile(t)
  const seen = []
  const derived = defineProduct({
    product: 'opencode',
    displayName: 'OpenCode',
    projection: 'whalerein/app-server/v1',
    serverVersion: '0.1.0',
    profileId: {
      derive: async canonicalDir => {
        seen.push(canonicalDir)
        return '0123456789abcdef'.repeat(2)
      },
    },
  })
  const identities = await Promise.all(Array.from({ length: 4 }, () =>
    createIdentity({ product: derived, profileContext: { name: 'workspace', dir: directory, home: root } })))
  const canonical = await realpath(directory)
  assert.equal(identities.every(value => value.profile_id === '0123456789abcdef'.repeat(2)), true)
  assert.equal(seen.length, 4)
  assert.equal(seen.every(dir => dir === canonical), true)
  assert.equal(identities[0].profile, 'workspace')
  assert.equal(identities[0].profile_dir, canonical)
  assert.equal(new Set(identities.map(value => value.incarnation_id)).size, identities.length)
  // Derived mode never reads or writes the durable ID file.
  assert.deepEqual(await readdir(directory), [])
})

test('rejects invalid or failing derived profile IDs', async t => {
  const { root, directory } = await profile(t)
  const context = { name: 'workspace', dir: directory, home: root }
  const withDerive = derive => defineProduct({
    product: 'opencode',
    displayName: 'OpenCode',
    projection: 'whalerein/app-server/v1',
    serverVersion: '0.1.0',
    profileId: { derive },
  })
  for (const derive of [
    () => 'UPPER',
    () => 'short',
    () => undefined,
    () => 42,
  ]) {
    await assert.rejects(createIdentity({ product: withDerive(derive), profileContext: context }), /Invalid app-server profile ID/)
  }
  await assert.rejects(createIdentity({
    product: withDerive(() => { throw new Error('derive exploded') }),
    profileContext: context,
  }), /derive exploded/)
  // A padded but valid derived ID is trimmed like the durable file value.
  const identity = await createIdentity({
    product: withDerive(() => `  ${'f'.repeat(32)}\n`),
    profileContext: context,
  })
  assert.equal(identity.profile_id, 'f'.repeat(32))
  assert.deepEqual(await readdir(directory), [])
})

test('semver parsing, comparison and minimum gates do not hardcode a product version', () => {
  assert.deepEqual(parseVersion('1.2.3-rc.1+build'), { core: [1, 2, 3], prerelease: ['rc', '1'] })
  assert.equal(parseVersion('bad'), null)
  assert.equal(parseVersion('1.2'), null)
  assert.equal(parseVersion('1.2.3-'), null)
  assert.equal(parseVersion(undefined), null)
  assert.equal(compareVersions('1.0.0', '1.0.0-rc.1') > 0, true)
  assert.equal(compareVersions('1.0.0-rc.1', '1.0.0') < 0, true)
  assert.equal(compareVersions('1.0.0-rc.2', '1.0.0-rc.10') < 0, true)
  assert.equal(compareVersions('1.0.0-rc.1', '1.0.0-rc.a') < 0, true)
  assert.equal(compareVersions('2.0.0', '1.9.9') > 0, true)
  assert.throws(() => compareVersions('bad', '1.0.0'), /valid semantic versions/)
  assert.throws(() => assertMinimumVersion('1.0.0', 'invalid'), /minimum version/)
  for (const version of ['bad', '0.1.8', '0.2.1', '0.2.2-beta.1', '0.2.2-rc.0']) {
    assert.throws(() => assertMinimumVersion(version, '0.2.2-rc.1'), /0.2.2-rc.1/)
  }
  for (const version of ['0.2.2', '0.2.2-rc.11', '0.2.3', '0.3.0', '1.0.0']) {
    assertMinimumVersion(version, '0.2.2-rc.1')
  }
  assert.throws(() => assertMinimumVersion('0.2.9', '0.3.0'), /0\.3\.0/)
  assert.throws(() => assertMinimumVersion('0.9.9', '1.0.0'), /1\.0\.0/)
  assert.throws(() => assertMinimumVersion('1.0.0-beta.1', '1.0.0-rc.1'), /1\.0\.0-rc\.1/)
  assertMinimumVersion('1.0.0', '1.0.0-rc.1')
  assert.throws(() => assertMinimumVersion('0.2.0', '0.3.0', 'custom message'), /custom message/)
})
