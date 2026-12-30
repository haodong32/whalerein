import assert from 'node:assert/strict'
import { test } from 'node:test'

import { ERROR } from '@whalerein/app-server-kit'

import { createClient } from '../src/client.js'
import { createModels } from '../src/models.js'
import { assistantMessage, createFakeOpenCode } from './fake-opencode.js'

test('lists grouped OpenCode v2 models with provider display names and default selection', async () => {
  const fake = createFakeOpenCode()
  const models = createModels({ client: createClient(fake.ctx, '/tmp/oc') })
  const listed = await models.list()
  assert.deepEqual(listed, {
    groups: [
      {
        id: 'fake',
        name: 'Fake',
        models: [
          { id: 'fake-model', name: 'Fake Model' },
          { id: 'other-model', name: 'Other Model' },
        ],
      },
    ],
    default_selection: { provider: 'fake', model: 'fake-model' },
    failures: [],
    effect_scope: 'session',
    complete: true,
  })
})

test('reads and switches native session model via ctx.session.switchModel', async () => {
  const fake = createFakeOpenCode()
  const session = await fake.ctx.session.create({ title: 'S1' })
  const models = createModels({ client: createClient(fake.ctx, '/tmp/oc') })

  // Fresh session: no session.model and no assistant messages.
  const initial = await models.read({ session_id: session.id })
  assert.deepEqual(initial, {
    pending: null,
    last_used: null,
    default_selection: { provider: 'fake', model: 'fake-model' },
    default_is_fallback: true,
    next: null,
    pending_known: true,
  })

  // Select model writes through to OpenCode v2 session.switchModel.
  const selected = await models.select({
    session_id: session.id,
    provider: 'fake',
    model: 'other-model',
  })
  assert.deepEqual(selected, {
    selected: { provider: 'fake', model: 'other-model' },
    effect_scope: 'session',
    default_persistence: 'unconfirmed',
  })
  assert.deepEqual(fake.state.switchModelCalls, [{
    sessionID: session.id,
    model: { providerID: 'fake', id: 'other-model' },
  }])

  // Fresh session after select: pending is set because last_used is null.
  const afterSelect = await models.read({ session_id: session.id })
  assert.deepEqual(afterSelect.pending, { provider: 'fake', model: 'other-model' })
  assert.deepEqual(afterSelect.next, { provider: 'fake', model: 'other-model' })
  assert.equal(afterSelect.default_is_fallback, false)

  // Once an assistant message uses that model, pending clears.
  fake.appendMessage(session.id, assistantMessage('m1', { model: { providerID: 'fake', id: 'other-model' } }))
  const afterTurn = await models.read({ session_id: session.id })
  assert.equal(afterTurn.pending, null)
  assert.deepEqual(afterTurn.last_used, { provider: 'fake', model: 'other-model' })
  assert.equal(afterTurn.pending_known, false)
})

test('validates model.read and model.select params and invalidates catalog cache', async () => {
  const fake = createFakeOpenCode()
  const session = await fake.ctx.session.create({})
  const models = createModels({ client: createClient(fake.ctx, '/tmp/oc') })

  await assert.rejects(models.read({}), error => error.code === ERROR.INVALID_PARAMS)
  await assert.rejects(models.select({}), error => error.code === ERROR.INVALID_PARAMS)
  await assert.rejects(models.select({ session_id: session.id, provider: 'fake', model: 'missing' }), error => error.code === ERROR.INVALID_PARAMS)
  await assert.rejects(models.select({ session_id: session.id, provider: 'fake', model: 'fake-model', effort: 'high' }), error => error.code === ERROR.INVALID_PARAMS)

  await models.list()
  fake.state.models = [{ id: 'new-model', providerID: 'fake', name: 'New Model' }]
  models.invalidateCatalog()
  const updated = await models.list()
  assert.deepEqual(updated.groups[0].models, [{ id: 'new-model', name: 'New Model' }])
  models.clear()
})
