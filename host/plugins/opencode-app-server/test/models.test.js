import assert from 'node:assert/strict'
import { ERROR } from '@whalerein/app-server-kit'
import { test } from 'node:test'

import { createClient } from '../src/client.js'
import { createModels } from '../src/models.js'
import { createFakeOpenCode, message } from './fake-opencode.js'

function assistant(id, { providerID = 'fake', modelID = 'fake-model', completed = 2 } = {}) {
  return {
    info: message(id, 'ses_1', 'assistant', {
      parentID: 'user-1',
      providerID,
      modelID,
      time: { created: 1, completed },
      finish: 'stop',
    }),
    parts: [],
  }
}

function setup(rows = []) {
  const fake = createFakeOpenCode()
  fake.addSession({ id: 'ses_1', title: '', time: { created: 1, updated: 1 } }, rows)
  const models = createModels({ client: createClient(fake.client, fake.state.directory) })
  return { fake, models }
}

test('a configured project model overrides the bundled provider default', async () => {
  const { models } = setup()
  assert.deepEqual(models.setConfig({ model: 'fake/other-model' }), { provider: 'fake', model: 'other-model' })
  const catalog = await models.list()
  assert.deepEqual(catalog.default_selection, { provider: 'fake', model: 'other-model' })
  const state = await models.read({ session_id: 'ses_1' })
  assert.deepEqual(state.default_selection, { provider: 'fake', model: 'other-model' })
  assert.deepEqual(await models.sendModel('ses_1', null), { providerID: 'fake', modelID: 'other-model' })
  assert.equal(models.setConfig({ model: '' }), null)
  assert.equal(models.setConfig({ model: 'invalid' }), null)
  assert.equal(models.setConfig({ model: '/model' }), null)
  assert.equal(models.setConfig({ model: 'provider/' }), null)
  assert.equal(models.setConfig(undefined), null)
  assert.deepEqual(await models.sendModel('ses_1', null), { providerID: 'fake', modelID: 'fake-model' })
  models.setConfig({ model: 'fake/fake-model' })
  // A native session model outranks the configured default.
  assert.deepEqual(await models.sendModel('ses_1', { provider: 'fake', model: 'other-model' }), { providerID: 'fake', modelID: 'other-model' })
})

test('probes config.get when the config hook has not fired yet', async () => {
  const fake = createFakeOpenCode()
  fake.addSession({ id: 'ses_1', title: '', time: { created: 1, updated: 1 } }, [])
  fake.state.config = { model: 'fake/other-model' }
  const models = createModels({ client: createClient(fake.client, fake.state.directory) })
  const catalog = await models.list()
  assert.deepEqual(catalog.default_selection, { provider: 'fake', model: 'other-model' })
  // The probe is attempted once and cached.
  fake.state.config = { model: 'fake/fake-model' }
  assert.deepEqual(await models.catalogDefault(), { provider: 'fake', model: 'other-model' })
  // The authoritative config hook overrides the probe, including clearing it.
  assert.equal(models.setConfig({}), null)
  assert.deepEqual(await models.catalogDefault(), { provider: 'fake', model: 'fake-model' })
})

test('a failing config.get probe falls back to the provider catalog', async () => {
  const fake = createFakeOpenCode()
  fake.addSession({ id: 'ses_1', title: '', time: { created: 1, updated: 1 } }, [])
  fake.state.errors['config.get'] = new Error('unavailable')
  const models = createModels({ client: createClient(fake.client, fake.state.directory) })
  assert.deepEqual(await models.catalogDefault(), { provider: 'fake', model: 'fake-model' })
})

test('lists the normalized provider catalog with the config default', async () => {
  const { models } = setup()
  const catalog = await models.list()
  assert.equal(catalog.groups.length, 1)
  assert.deepEqual(catalog.default_selection, { provider: 'fake', model: 'fake-model' })
  assert.equal(catalog.complete, true)
  assert.equal(catalog.effect_scope, 'next_message')
  assert.deepEqual(models.methods, {
    'model.list': models.list,
    'model.read': models.read,
    'model.select': models.select,
  })
})

test('reads an empty session model state', async () => {
  const { models } = setup()
  const state = await models.read({ session_id: 'ses_1' })
  assert.deepEqual(state, {
    pending: null,
    last_used: null,
    default_selection: { provider: 'fake', model: 'fake-model' },
    default_is_fallback: true,
    next: null,
    pending_known: true,
  })
})

test('reads the last assistant model and the plugin-local override', async () => {
  const { models } = setup([assistant('a1'), assistant('a2', { providerID: 'fake', modelID: 'other-model' })])
  const before = await models.read({ session_id: 'ses_1' })
  assert.deepEqual(before.last_used, { provider: 'fake', model: 'other-model' })
  assert.equal(before.next, null)
  assert.equal(before.default_is_fallback, true)
  const selected = await models.select({ session_id: 'ses_1', provider: 'fake', model: 'fake-model' })
  assert.deepEqual(selected, {
    selected: { provider: 'fake', model: 'fake-model' },
    effect_scope: 'next_message',
    default_persistence: 'unconfirmed',
  })
  const after = await models.read({ session_id: 'ses_1' })
  assert.deepEqual(after.next, { provider: 'fake', model: 'fake-model' })
  assert.deepEqual(after.pending, { provider: 'fake', model: 'fake-model' })
  assert.equal(after.pending_known, true)
  assert.equal(after.default_is_fallback, false)
})

test('reports no pending change once the override matches the last turn', async () => {
  const fake = createFakeOpenCode()
  fake.addSession({ id: 'ses_1', title: '', time: { created: 1, updated: 1 } }, [])
  const client = {
    sessionMessages: async () => fake.state.messages.get('ses_1') ?? [],
    providers: async () => fake.state.providers,
  }
  const models = createModels({ client })
  await models.select({ session_id: 'ses_1', provider: 'fake', model: 'fake-model' })
  fake.appendMessage('ses_1', assistant('a1').info)
  const state = await models.read({ session_id: 'ses_1' })
  assert.equal(state.pending, null)
  assert.equal(state.pending_known, false)
  assert.deepEqual(state.next, { provider: 'fake', model: 'fake-model' })
})

test('validates model selection params', async () => {
  const { models } = setup()
  await assert.rejects(models.read({}), error => error.code === ERROR.INVALID_PARAMS)
  await assert.rejects(models.read({ session_id: 'missing' }), error => error.code === ERROR.NOT_FOUND)
  await assert.rejects(models.select({}), error => error.code === ERROR.INVALID_PARAMS)
  await assert.rejects(models.select({ session_id: 'ses_1' }), error => error.code === ERROR.INVALID_PARAMS)
  await assert.rejects(
    models.select({ session_id: 'ses_1', provider: 'nope', model: 'fake-model' }),
    error => error.code === ERROR.INVALID_PARAMS,
  )
  await assert.rejects(
    models.select({ session_id: 'ses_1', provider: 'fake', model: 'nope' }),
    error => error.code === ERROR.INVALID_PARAMS,
  )
  await assert.rejects(
    models.select({ session_id: 'ses_1', provider: 'fake', model: 'fake-model', effort: 'high' }),
    error => error.code === ERROR.INVALID_PARAMS,
  )
  const noEffort = await models.select({ session_id: 'ses_1', provider: 'fake', model: 'fake-model', effort: null })
  assert.equal(noEffort.selected.model, 'fake-model')
})

test('applies selection, native session model and catalog default in that order', async () => {
  const { models } = setup()
  assert.deepEqual(await models.sendModel('ses_1', null), { providerID: 'fake', modelID: 'fake-model' })
  assert.deepEqual(
    await models.sendModel('ses_1', { provider: 'fake', model: 'other-model' }),
    { providerID: 'fake', modelID: 'other-model' },
  )
  await models.select({ session_id: 'ses_1', provider: 'fake', model: 'fake-model' })
  assert.deepEqual(
    await models.sendModel('ses_1', { provider: 'fake', model: 'other-model' }),
    { providerID: 'fake', modelID: 'fake-model' },
  )
  const emptyCatalog = createModels({
    client: {
      sessionMessages: async () => [],
      providers: async () => ({ providers: [], default: {} }),
    },
  })
  assert.equal(await emptyCatalog.sendModel('ses_1', null), undefined)
})

test('caches the catalog, forgets overrides and clears state', async () => {
  let providerCalls = 0
  const fake = createFakeOpenCode()
  fake.addSession({ id: 'ses_1', title: '', time: { created: 1, updated: 1 } }, [])
  const models = createModels({
    client: createClient({
      session: { async messages() { return [] } },
      config: {
        async providers() {
          providerCalls += 1
          return fake.state.providers
        },
      },
    }, fake.state.directory),
  })
  await models.list()
  await models.list()
  await models.catalogDefault()
  assert.equal(providerCalls, 1)
  await models.select({ session_id: 'ses_1', provider: 'fake', model: 'fake-model' })
  assert.deepEqual(models.overrideFor('ses_1'), { provider: 'fake', model: 'fake-model' })
  models.forget('ses_1')
  assert.equal(models.overrideFor('ses_1'), null)
  models.clear()
  await models.list()
  assert.equal(providerCalls, 2)
})

test('a failing catalog is reported as unavailable and recoverable', async () => {
  const models = createModels({
    client: createClient({
      session: { async messages() { return [] } },
      config: {
        async providers() {
          throw Object.assign(new Error('boom'), { status: 500 })
        },
      },
    }, '/tmp/oc'),
  })
  await assert.rejects(models.list(), error => error.code === ERROR.UNAVAILABLE)
  assert.equal(await models.catalogDefault(), null)
  // The failed load is not cached forever; the next call re-reads.
  assert.equal(await models.catalogDefault(), null)
})
