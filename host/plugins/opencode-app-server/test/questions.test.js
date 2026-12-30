import assert from 'node:assert/strict'
import { test } from 'node:test'

import { ERROR } from '@whalerein/app-server-kit'

import { createClient } from '../src/client.js'
import { createQuestions, normalizeForm, toFormAnswer } from '../src/questions.js'
import { createAppServer } from '../src/server.js'
import { createFakeOpenCode, createFixture } from './fake-opencode.js'

const SAMPLE_FORM = {
  id: 'frm_1',
  sessionID: 'ses_1',
  title: '下一个测试哪个能力？',
  fields: [
    {
      key: 'capability',
      type: 'string',
      title: '下一个测试哪个能力？',
      description: '选择一项',
      options: [
        { value: 'browser', label: 'In-app browser (Recommended)', description: '加载 browser skill' },
        { value: 'subagent', label: 'Subagent 委派', description: '启动子代理' },
      ],
      custom: true,
    },
    {
      key: 'extras',
      type: 'multiselect',
      title: '附加项',
      options: [
        { value: 'a', label: 'Alpha' },
        { value: 'b', label: 'Beta' },
      ],
    },
    { key: 'confirm', type: 'boolean', title: '确认执行' },
    { key: 'retries', type: 'integer', title: '重试次数' },
    { key: 'secret_default', type: 'string', hidden: true, default: 'v1' },
  ],
}

test('normalizeForm converts OpenCode v2 forms into RFC question batches and skips hidden fields', () => {
  const item = normalizeForm(SAMPLE_FORM, { epoch: 'ep_1', version: 3 })
  assert.equal(item.question_id, 'frm_1')
  assert.equal(item.session_id, 'ses_1')
  assert.equal(item.source_epoch, 'ep_1')
  assert.equal(item.version, 3)
  assert.equal(item.state, 'open')
  assert.equal(item.answerable, true)
  assert.equal(item.questions.length, 4)
  assert.equal(item.questions[0].id, 'capability')
  assert.equal(item.questions[0].options[0].label, 'In-app browser (Recommended)')
  assert.equal(item.questions[0].multiSelect, false)
  assert.equal(item.questions[1].multiSelect, true)
  assert.deepEqual(item.questions[2].options, [{ label: 'Yes' }, { label: 'No' }])

  assert.equal(normalizeForm(null), null)
  assert.equal(normalizeForm({ id: 'frm_empty', sessionID: 'ses_1', title: 'Empty', fields: [] }), null)
})

test('toFormAnswer maps labels to option values, handles custom text, and validates types', () => {
  const mapped = toFormAnswer(SAMPLE_FORM, {
    answers: [
      { id: 'capability', selected: ['In-app browser (Recommended)'] },
      { id: 'extras', selected: ['Alpha'], custom: 'gamma' },
      { id: 'confirm', selected: ['Yes'] },
      { id: 'retries', selected: [], custom: '3' },
    ],
  })
  assert.deepEqual(mapped, {
    capability: 'browser',
    extras: ['a', 'gamma'],
    confirm: true,
    retries: 3,
    secret_default: 'v1',
  })

  const customString = toFormAnswer(SAMPLE_FORM, {
    answers: [
      { id: 'capability', selected: [], custom: '自定义能力' },
      { id: 'extras', selected: [] },
      { id: 'confirm', selected: ['No'] },
      { id: 'retries', selected: ['0'] },
    ],
  })
  assert.equal(customString.capability, '自定义能力')
  assert.equal(customString.confirm, false)
  assert.equal(customString.retries, 0)

  assert.throws(() => toFormAnswer(SAMPLE_FORM, {}), { code: ERROR.INVALID_PARAMS })
  assert.throws(() => toFormAnswer(SAMPLE_FORM, { answers: [null] }), { code: ERROR.INVALID_PARAMS })
  assert.throws(() => toFormAnswer(SAMPLE_FORM, { answers: [{ id: 'capability', selected: [1] }] }), { code: ERROR.INVALID_PARAMS })
  assert.throws(() => toFormAnswer(SAMPLE_FORM, { answers: [{ id: 'capability', selected: [], custom: 123 }] }), { code: ERROR.INVALID_PARAMS })
  assert.throws(
    () => toFormAnswer(SAMPLE_FORM, { answers: [{ id: 'confirm', selected: ['maybe'] }] }),
    { code: ERROR.INVALID_PARAMS },
  )
  assert.throws(
    () => toFormAnswer(SAMPLE_FORM, { answers: [{ id: 'retries', selected: [], custom: '1.5' }] }),
    { code: ERROR.INVALID_PARAMS },
  )
  // Missing answer falls back to field default when present.
  const withDefaults = toFormAnswer(
    {
      id: 'frm_def',
      sessionID: 'ses_1',
      title: 'Defaults',
      fields: [
        { key: 'a', type: 'string', title: 'A', default: 'fallback' },
        { key: 'b', type: 'string', title: 'B' },
      ],
    },
    { answers: [] },
  )
  assert.deepEqual(withDefaults, { a: 'fallback' })
})

test('createQuestions hydrates, answers with guard CAS, cancels, and notifies on changes', async () => {
  const changed = []
  const replies = []
  const cancels = []
  let remoteForms = [SAMPLE_FORM]
  const client = {
    async formList() { return remoteForms },
    async formReply(sessionId, formId, answer) {
      replies.push({ sessionId, formId, answer })
      remoteForms = remoteForms.filter(f => f.id !== formId)
    },
    async formCancel(sessionId, formId) {
      cancels.push({ sessionId, formId })
      remoteForms = remoteForms.filter(f => f.id !== formId)
    },
  }

  const questions = createQuestions({ client, onChanged: sid => changed.push(sid) })
  const listed = await questions.methods['question.list']({ session_id: 'ses_1' })
  assert.equal(listed.availability, 'available')
  assert.equal(listed.items.length, 1)
  assert.equal(questions.hasOpen('ses_1'), true)
  assert.equal(changed.length, 1)

  const guard = listed.items[0].guard
  await assert.rejects(
    questions.methods['question.answer']({ question_id: 'frm_1', guard: 'wrong', answer: { answers: [] } }),
    { code: ERROR.GUARD_MISMATCH },
  )

  const res = await questions.methods['question.answer']({
    question_id: 'frm_1',
    guard,
    answer: {
      answers: [
        { id: 'capability', selected: ['Subagent 委派'] },
        { id: 'extras', selected: ['Beta'] },
        { id: 'confirm', selected: ['Yes'] },
        { id: 'retries', selected: [], custom: '2' },
      ],
    },
  })
  assert.deepEqual(res, { outcome: 'confirmed' })
  assert.equal(replies.length, 1)
  assert.equal(replies[0].answer.capability, 'subagent')
  assert.equal(questions.hasOpen('ses_1'), false)

  // Already resolved returns already_resolved instead of failing.
  assert.deepEqual(
    await questions.methods['question.answer']({ question_id: 'frm_1', guard, answer: { answers: [] } }),
    { outcome: 'already_resolved' },
  )

  // Cancel path via form.created event.
  const form2 = {
    id: 'frm_2',
    sessionID: 'ses_1',
    title: 'Cancel me',
    fields: [{ key: 'q', type: 'string', title: 'Question' }],
  }
  remoteForms = [form2]
  const item2 = questions.created({ form: form2 })
  assert.ok(item2)
  assert.deepEqual(
    await questions.methods['question.cancel']({ question_id: 'frm_2', guard: item2.guard }),
    { outcome: 'cancelled' },
  )
  assert.equal(cancels.length, 1)
  assert.deepEqual(
    await questions.methods['question.cancel']({ question_id: 'frm_2', guard: item2.guard }),
    { outcome: 'already_resolved' },
  )

  // Event-driven replied/cancelled removal and hydrate pruning.
  remoteForms = [form2]
  questions.created({ form: form2 })
  assert.equal(questions.replied({ id: 'frm_2', sessionID: 'ses_1' }), true)
  questions.created({ form: form2 })
  assert.equal(questions.cancelled({ id: 'frm_2', sessionID: 'ses_1' }), true)
  questions.created({ form: form2 })
  remoteForms = []
  await questions.hydrate('ses_1')
  assert.equal(questions.hasOpen('ses_1'), false)
  assert.equal(await questions.hydrate(''), 0)
  const failingQuestions = createQuestions({
    client: { async formList() { throw new Error('offline') } },
  })
  assert.equal(await failingQuestions.hydrate('ses_1'), 0)
  await assert.rejects(questions.methods['question.list']({ session_id: '' }), { code: ERROR.INVALID_PARAMS })
  questions.created({ form: form2 })
  await assert.rejects(
    questions.methods['question.cancel']({ question_id: 'frm_2', guard: 'wrong-guard' }),
    { code: ERROR.GUARD_MISMATCH },
  )
  questions.closeSession('ses_1')
  assert.equal(questions.hasOpen('ses_1'), false)
  questions.clear()
})

test('client form methods and server form events integrate end-to-end', async () => {
  const replies = []
  const cancels = []
  const form = {
    id: 'frm_srv_1',
    sessionID: 'ses_1',
    title: 'Server Form',
    fields: [{ key: 'choice', type: 'string', title: 'Pick', options: [{ value: 'a', label: 'A' }] }],
  }
  const client = createClient({
    session: {
      form: {
        async list() { return { data: [form] } },
        async reply(call) { replies.push(call) },
        async cancel(call) { cancels.push(call) },
      },
    },
  })
  assert.equal((await client.formList('ses_1')).length, 1)
  await client.formReply('ses_1', 'frm_srv_1', { choice: 'a' })
  await client.formCancel('ses_1', 'frm_srv_1', 'dismissed')
  assert.equal(replies.length, 1)
  assert.equal(cancels.length, 1)

  // Missing form API returns empty list gracefully.
  assert.deepEqual(await createClient({ session: {} }).formList('ses_1'), [])

  // Server routes form.created, form.replied, and form.cancelled events.
  const fixture = await createFixture()
  const fake = createFakeOpenCode({
    directory: fixture.directory,
    configDir: fixture.configDir,
    sessions: [{ id: 'ses_1', title: 'One', time: { created: 1, updated: 2 } }],
  })
  let serverForms = [form]
  fake.ctx.session.form = {
    async list() { return serverForms },
    async reply(call) { replies.push(call); serverForms = [] },
    async cancel(call) { cancels.push(call); serverForms = [] },
  }
  const server = await createAppServer({
    ctx: fake.ctx,
    options: { transport: false, subscribeEvents: false, env: { XDG_CONFIG_HOME: fixture.root } },
  })
  try {
    await server.handleEvent({ id: 'e_f1', type: 'form.created', data: { form } }, fixture.directory)
    const listed = await server.methods['question.list']({})
    assert.equal(listed.items.length, 1)
    const wait = await server.methods['session.wait_state']({ session_id: 'ses_1' })
    assert.deepEqual(wait.state.pending_input, ['question'])
    await server.handleEvent({ id: 'e_f2', type: 'form.replied', data: { id: 'frm_srv_1', sessionID: 'ses_1', answer: { choice: 'a' } } }, fixture.directory)
    assert.equal((await server.methods['question.list']({})).items.length, 0)
    await server.handleEvent({ id: 'e_f3', type: 'form.created', data: { form } }, fixture.directory)
    await server.handleEvent({ id: 'e_f4', type: 'form.cancelled', data: { id: 'frm_srv_1', sessionID: 'ses_1' } }, fixture.directory)
    assert.equal((await server.methods['question.list']({})).items.length, 0)
  } finally {
    await server.close()
  }
})
