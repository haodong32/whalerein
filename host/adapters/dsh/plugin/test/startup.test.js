// Startup/disposal lifecycle for the bridge plugin.
//
// DSH may compose and dispose a plugin at any time. A dispose that lands while
// `start()` is still between awaits must not leave a published announcement, a
// channel secret or a listening socket behind.

import assert from 'node:assert/strict'
import { mkdtemp, readdir, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

import test from 'node:test'

import { apply } from '../index.js'

function stubContext(effects = []) {
  return {
    connection: { authenticatedUrl: (origin) => `${origin}/?token=stub` },
    webServer: { getOrigin: () => 'http://127.0.0.1:1' },
    get: () => null,
    on: () => () => {},
    effect: (dispose) => effects.push(dispose),
  }
}

async function withHome(t, run) {
  const home = await mkdtemp(join(tmpdir(), 'whalerein-dsh-startup-'))
  const previous = process.env.DSH_PROFILE
  process.env.DSH_PROFILE = 'web'
  try {
    await run(home)
  } finally {
    if (previous === undefined) delete process.env.DSH_PROFILE
    else process.env.DSH_PROFILE = previous
    await rm(home, { recursive: true, force: true })
  }
}

function pluginFor(home, ctx) {
  return apply(ctx, {
    dsh_home: home,
    dsh_version: '0.2.2-rc.1',
    instance_id: 'inst-startup',
    features: ['session_list', 'session_events', 'session_state'],
  })
}

/**
 * Close any listener a broken start leaked after disposal. Without this a
 * regression would hang the test file instead of failing it.
 */
function releaseLeakedChannel(t, plugin) {
  t.after(async () => {
    const live = typeof plugin.channel === 'function' ? plugin.channel() : null
    if (live) await live.close().catch(() => {})
  })
}

/** Announcements, secrets and enrollments that would make a bridge live. */
async function liveArtifacts(home) {
  const instances = join(home, 'whalerein-hub', 'instances')
  const entries = await readdir(instances).catch(() => [])
  return entries.filter((name) => (
    name.endsWith('.secret')
    || name.endsWith('.enrollment.json')
    || (name.endsWith('.json') && !name.endsWith('-registration.json'))
  )).sort()
}

test('disposing during startup leaves no live announcement', async (t) => {
  await withHome(t, async (home) => {
    const ctx = stubContext()
    const plugin = pluginFor(home, ctx)
    releaseLeakedChannel(t, plugin)
    // The dispose wins before the first await resolves.
    await plugin.shutdown()
    await plugin.start()

    assert.equal(plugin.ready, false)
    assert.equal(plugin.registration(), null)
    assert.deepEqual(await liveArtifacts(home), [])
  })
})

test('disposing while the channel binds still removes every live artifact', async (t) => {
  await withHome(t, async (home) => {
    const ctx = stubContext()
    const plugin = pluginFor(home, ctx)
    releaseLeakedChannel(t, plugin)
    // Wait until the registration is loaded; the listener may already be
    // binding, which is the window where a dispose used to leak the channel.
    for (let attempt = 0; attempt < 500 && plugin.registration() === null; attempt += 1) {
      await new Promise((resolve) => setTimeout(resolve, 1))
    }
    assert.notEqual(plugin.registration(), null)
    await plugin.shutdown()
    await plugin.start()

    assert.equal(plugin.ready, false)
    assert.deepEqual(await liveArtifacts(home), [])
  })
})

test('a normal start publishes exactly one announcement and dispose removes it', async (t) => {
  await withHome(t, async (home) => {
    const ctx = stubContext()
    const plugin = pluginFor(home, ctx)
    releaseLeakedChannel(t, plugin)
    await plugin.start()

    assert.equal(plugin.ready, true)
    assert.equal(plugin.profile, 'web')
    const published = await liveArtifacts(home)
    assert.equal(published.filter((name) => name.endsWith('.json')).length, 1)
    assert.equal(published.filter((name) => name.endsWith('.secret')).length, 1)

    await plugin.shutdown()
    assert.deepEqual(await liveArtifacts(home), [])
  })
})