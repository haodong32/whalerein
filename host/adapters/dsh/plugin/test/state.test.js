import assert from 'node:assert/strict'
import { mkdtemp, readFile, stat, writeFile, mkdir } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'

import { detectFeatures, BRIDGE_PROTOCOL, BRIDGE_VERSION } from '../src/constants.js'
import {
  announcementPaths,
  chooseSlot,
  detectProfile,
  ensurePrivateDir,
  loadRegistration,
  publishAnnouncement,
  readJson,
  registrationKey,
  removeAnnouncement,
  resolveDshHome,
  revokeRegistration,
  sanitizeProfile,
  trustHub,
  writePrivateFile,
} from '../src/state.js'

async function home() {
  return mkdtemp(join(tmpdir(), 'whalerein-bridge-state-'))
}

test('DSH home precedence is explicit, env, then the user profile', () => {
  assert.equal(resolveDshHome({ DSH_HOME: '/custom', HOME: '/home/u' }), '/custom')
  assert.equal(resolveDshHome({ DSH_HOME: '   ', HOME: '/home/u' }), join('/home/u', '.dsh'))
  assert.equal(resolveDshHome({ HOME: '/home/u' }), join('/home/u', '.dsh'))
})

test('private files are owner-only and survive a rewrite', async () => {
  const dir = await home()
  const path = join(dir, 'nested', 'state.json')
  await writePrivateFile(path, '{"a":1}')
  assert.deepEqual(await readJson(path), { a: 1 })
  if (process.platform !== 'win32') {
    const mode = (await stat(path)).mode & 0o777
    assert.equal(mode, 0o600)
    const dirMode = (await stat(join(dir, 'nested'))).mode & 0o777
    assert.equal(dirMode, 0o700)
  }
  await ensurePrivateDir(join(dir, 'nested'))
  assert.equal(await readJson(join(dir, 'missing.json')), null)
})

test('profile detection prefers explicit environment and then a unique install', async () => {
  const dir = await home()
  assert.equal(
    await detectProfile({ env: { DSH_PROFILE: 'custom' }, home: dir, moduleUrl: 'file:///tmp/x.js' }),
    'custom',
  )
  const profile = join(dir, 'profiles', 'web')
  await mkdir(join(profile, 'node_modules', '@whalerein', 'hub-dsh-bridge'), { recursive: true })
  await writeFile(join(profile, 'package.json'), '{}')
  await writeFile(
    join(profile, 'node_modules', '@whalerein', 'hub-dsh-bridge', 'package.json'),
    JSON.stringify({ name: '@whalerein/hub-dsh-bridge' }),
  )
  const moduleUrl = `file://${join(profile, 'node_modules', '@whalerein', 'hub-dsh-bridge', 'index.js')}`
  assert.equal(await detectProfile({ env: {}, home: dir, moduleUrl }), 'web')
  assert.equal(
    await detectProfile({ env: {}, home: dir, moduleUrl: 'file:///usr/lib/other/index.js' }),
    'web',
  )
  assert.equal(await detectProfile({ env: {}, home: join(dir, 'empty'), moduleUrl: 'file:///x.js' }), 'web')
})

test('registration slots never collide and slot one survives a restart', async () => {
  assert.equal(chooseSlot([]), 1)
  assert.equal(chooseSlot([1]), 2)
  assert.equal(chooseSlot([1, 2, 3]), 4)
  assert.equal(chooseSlot(Array.from({ length: 8 }, (_, i) => i + 1)), 9)

  const dir = await home()
  const first = await loadRegistration({ home: dir, profile: 'web', liveSlots: [], instanceId: 'i1' })
  assert.equal(first.state.slot, 1)
  const restarted = await loadRegistration({ home: dir, profile: 'web', liveSlots: [], instanceId: 'i2' })
  assert.equal(restarted.state.registration_id, first.state.registration_id)
  const sibling = await loadRegistration({ home: dir, profile: 'web', liveSlots: [1], instanceId: 'i3' })
  assert.equal(sibling.state.slot, 2)
  assert.notEqual(sibling.state.registration_id, first.state.registration_id)
})

test('first enrollment pins one Hub and revocation clears it', async () => {
  const dir = await home()
  const { path, state } = await loadRegistration({ home: dir, profile: 'web', instanceId: 'i1' })
  assert.equal(state.hub_id, null)
  const trusted = await trustHub(path, state, 'hub-a')
  assert.equal(trusted.hub_id, 'hub-a')
  assert.equal((await readJson(path)).hub_id, 'hub-a')
  const revoked = await revokeRegistration(path, trusted)
  assert.equal(revoked.hub_id, null)
  assert.equal((await readJson(path)).hub_id, null)
})

test('announcements and secrets are written then removed together', async () => {
  const dir = await home()
  const paths = announcementPaths(dir, 'web', 'inst')
  await publishAnnouncement(
    paths,
    {
      protocol: BRIDGE_PROTOCOL,
      bridge_version: BRIDGE_VERSION,
      profile: 'web',
      registration_id: 'reg',
      instance_id: 'inst',
      addr: '127.0.0.1:1',
    },
    'ab'.repeat(32),
  )
  assert.equal((await readJson(paths.announce)).instance_id, 'inst')
  assert.equal((await readJson(paths.enrollment)) , null)
  assert.equal((await readFile(paths.secret, 'utf8')).trim(), 'ab'.repeat(32))
  await removeAnnouncement(paths)
  assert.equal(await readJson(paths.announce), null)
  assert.equal(await readJson(paths.secret), null)
})

test('feature detection follows composed DSH services', () => {
  const none = { get: () => undefined }
  assert.deepEqual(detectFeatures(none), [])
  const full = {
    get: (name) => ({ sessionController: {}, userQuestions: {}, approval: {} })[name],
  }
  const features = detectFeatures(full)
  assert.ok(features.includes('session_list'))
  assert.ok(features.includes('question_answer'))
  assert.ok(features.includes('approval_waterfall'))
})

test('profile names are sanitized and registration keys are opaque', () => {
  assert.equal(sanitizeProfile('a/b c'), 'a_b_c')
  assert.equal(sanitizeProfile('web'), 'web')
  const key = registrationKey('web', 'reg')
  assert.equal(key.length, 16)
  assert.ok(!key.includes('web'))
})
test('removing an already removed announcement is a no-op', async () => {
  const dir = await home()
  const paths = announcementPaths(dir, 'web', 'inst')
  await removeAnnouncement(paths)
  await removeAnnouncement(paths)
  assert.equal(await readJson(paths.announce), null)
})
