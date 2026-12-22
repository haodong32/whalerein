import assert from 'node:assert/strict'
import { chmod, mkdir, mkdtemp, readFile, realpath, rm, symlink, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { test } from 'node:test'
import { assertDshVersion, createIdentity, loadProfileId, profileHash } from '../src/identity.js'

async function profile(t) {
  const root = await mkdtemp(join(tmpdir(), 'dsh-identity-'))
  t.after(() => rm(root, { recursive: true, force: true }))
  const directory = join(root, 'profile')
  await mkdir(directory)
  return { root, directory }
}

test('concurrent launches publish one durable profile ID and independent incarnations', async t => {
  const { root, directory } = await profile(t)
  const identities = await Promise.all(Array.from({ length: 24 }, () =>
    createIdentity({ name: 'profile', dir: directory, home: root }, '0.2.2-rc.1')))
  const ids = new Set(identities.map(value => value.profile_id))
  assert.equal(ids.size, 1)
  assert.equal((await readFile(join(directory, 'run', 'profile-id'), 'utf8')).trim(), identities[0].profile_id)
  assert.equal(new Set(identities.map(value => value.incarnation_id)).size, identities.length)
  assert.equal(await loadProfileId(directory), identities[0].profile_id)
  assert.equal(identities[0].pid, process.pid)
  assert.equal(identities[0].dsh_home, await realpath(root))
})

test('falls back to the canonical profile hash on a read-only profile', {
  skip: process.platform === 'win32' || process.getuid?.() === 0 ? 'Requires POSIX permission checks as a normal user' : false,
}, async t => {
  const { root, directory } = await profile(t)
  const linked = join(root, 'linked')
  await symlink(directory, linked)
  await chmod(directory, 0o500)
  try {
    assert.equal(await loadProfileId(linked), profileHash(await realpath(directory)))
  } finally {
    await chmod(directory, 0o700)
  }
})

test('rejects corrupted profile identity and unsupported DSH versions', async t => {
  const { directory } = await profile(t)
  await mkdir(join(directory, 'run'))
  await writeFile(join(directory, 'run', 'profile-id'), 'corrupted')
  await assert.rejects(loadProfileId(directory), /Invalid DSH app-server profile ID/)
  for (const version of ['bad', '0.1.8', '0.2.1', '0.2.2-beta.1', '0.2.2-rc.0']) {
    assert.throws(() => assertDshVersion(version), /0.2.2-rc.1/)
  }
  for (const version of ['0.2.2', '0.2.2-rc.11', '0.2.3', '0.3.0', '1.0.0']) assertDshVersion(version)
  await assert.rejects(createIdentity({}, '0.2.2-rc.1'), /requires a profile context/)
})

test('compares DSH versions against the supplied minimum version', () => {
  // The default minimum comes from MIN_DSH_VERSION; the comparator itself must
  // not hardcode its minor/patch parts, or raising the constant would silently
  // keep accepting versions below the new minimum.
  assert.throws(() => assertDshVersion('0.2.9', '0.3.0'), /0\.3\.0/)
  assert.throws(() => assertDshVersion('0.9.9', '1.0.0'), /1\.0\.0/)
  assert.throws(() => assertDshVersion('1.0.0-beta.1', '1.0.0-rc.1'), /1\.0\.0-rc\.1/)
  assert.throws(() => assertDshVersion('0.2.2-rc.0', '0.2.2-rc.1'), /0\.2\.2-rc\.1/)
  for (const version of ['0.3.0', '1.0.0', '1.0.0-rc.1', '1.0.0-rc.2', '1.0.0-rc.10']) {
    assertDshVersion(version, version)
  }
  assertDshVersion('0.3.1', '0.3.0')
  assertDshVersion('1.0.0', '1.0.0-rc.1')
})
