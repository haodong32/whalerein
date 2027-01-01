import assert from 'node:assert/strict'
import { mkdirSync, rmSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { test } from 'node:test'

import { createAppServer } from '../src/server.js'
import { createFakeOpenCode, createFixture, createTransportClient } from './fake-opencode.js'
import { addSession, createHarness } from './harness.js'

const PNG_BYTES = Buffer.from(
  '89504e470d0a1a0a0000000d49484452000000010000000108060000001f15c4890000000a49444154789c63000100000500010d0a2db40000000049454e44ae426082',
  'hex',
)

function attachmentNames(message) {
  return message.blocks.filter(block => block.type === 'attachment').map(block => block.name)
}

function assistantText(id, text, updated = 1000) {
  return {
    id,
    type: 'assistant',
    time: { created: updated, completed: updated + 1 },
    content: [{ type: 'text', text }],
  }
}

function writeChart(directory, name = 'chart.png') {
  writeFileSync(join(directory, name), PNG_BYTES)
}

function watchClient() {
  return { signal: new AbortController().signal, cleanups: new Set() }
}

test('opencode-app-server promotes Markdown images for native location.directory sessions and serves them via attachment.open/pull/close', async () => {
  const { fixture, fake, server } = await createHarness()
  const workspace = fixture.directory
  mkdirSync(join(workspace, 'images'), { recursive: true })
  writeChart(workspace, 'chart.png')
  writeChart(workspace, 'table.png')
  writeChart(join(workspace, 'images'), 'nested.png')
  // Valid raster image outside the workspace: a relative `..` reference must stay contained.
  writeChart(fixture.root, 'outside.png')
  const absPath = join(workspace, 'table.png')
  const session = addSession(fake, 'ses_img', [
    assistantText('msg_a1', [
      `| A |\n| --- |\n| ![TableShot](${absPath}) |`,
      '![Solo](./chart.png)',
      '![Nested](images/nested.png)',
      '![Escape](../outside.png)',
    ].join('\n\n')),
  ], { directory: workspace, title: 'Images', updated: 1000 })
  // Native OpenCode v2 Session.Info carries the workspace only under location.directory.
  assert.equal(session.directory, undefined)
  assert.equal(session.location.directory, workspace)

  try {
    const listed = await server.methods['session.list']({})
    assert.equal(listed.items.length, 1)
    assert.equal(listed.items[0].session_id, 'ses_img')
    assert.equal(listed.items[0].cwd, workspace)

    const client = watchClient()
    const page = await server.methods['session.history']({ session_id: 'ses_img' }, client)
    assert.equal(page.messages.length, 1)
    assert.deepEqual(attachmentNames(page.messages[0]), ['TableShot', 'Solo', 'Nested'])
    assert.ok(!page.messages[0].blocks.some(block => block.type === 'attachment' && block.name === 'Escape'))
    assert.match(page.messages[0].text, /!\[Escape\]\(\.\.\/outside\.png\)/)
    assert.ok(!page.messages[0].text.includes('./chart.png'))
    assert.ok(!page.messages[0].text.includes('images/nested.png'))

    const tableAttachment = page.messages[0].blocks.find(block => block.type === 'attachment' && block.name === 'TableShot')
    const opened = await server.methods['attachment.open']({
      session_id: 'ses_img',
      attachment_ref: {
        attachmentId: tableAttachment.native.attachment_id,
        mediaType: tableAttachment.native.media_type,
        bytes: tableAttachment.native.bytes,
        name: tableAttachment.native.name,
      },
    }, client)
    assert.equal(opened.media_type, 'image/png')
    assert.equal(opened.size, PNG_BYTES.length)

    const pulled = await server.methods['attachment.pull']({ handle: opened.handle, offset: 0 }, client)
    assert.equal(pulled.final, true)
    assert.deepEqual(Buffer.from(pulled.data_base64, 'base64'), PNG_BYTES)
    await server.methods['attachment.close']({ handle: opened.handle }, client)
  } finally {
    await server.close()
    rmSync(fixture.root, { recursive: true, force: true })
  }
})

test('live settled watch promotes workspace-relative images for a listed native session', async () => {
  const { fixture, fake, server, client, event, tick } = await createHarness()
  const workspace = fixture.directory
  mkdirSync(join(workspace, 'images'), { recursive: true })
  writeChart(workspace, 'chart.png')
  writeChart(join(workspace, 'images'), 'nested.png')
  addSession(fake, 'ses_live', [
    assistantText('msg_a1', 'Relative:\n\n![Solo](./chart.png)\n\nNested:\n\n![Nested](images/nested.png)\n\nDone.'),
  ], { directory: workspace, title: 'Live', updated: 1000 })

  try {
    await server.methods['session.list']({})
    await server.methods['session.watch']({ session_id: 'ses_live' }, client)
    await tick()
    client.take('history.batch') // discard the empty opening batch

    await event('session.execution.started', { sessionID: 'ses_live' })
    await event('session.step.started', { sessionID: 'ses_live', assistantMessageID: 'msg_a1' })
    await event('session.step.ended', { sessionID: 'ses_live', assistantMessageID: 'msg_a1', finish: 'stop' })
    await event('session.execution.succeeded', { sessionID: 'ses_live' })

    const settled = client.take('history.batch').flatMap(frame => frame.messages ?? [])
      .filter(message => message.message_id === 'msg_a1')
    assert.equal(settled.length, 1)
    assert.deepEqual(attachmentNames(settled[0]), ['Solo', 'Nested'])
    assert.ok(!settled[0].text.includes('./chart.png'))
    assert.ok(settled[0].text.includes('Done.'))
  } finally {
    await server.close()
    rmSync(fixture.root, { recursive: true, force: true })
  }
})

test('watch opened before any list/create resolves the native session directory for settled promotion', async () => {
  const { fixture, fake, server, client, event, tick } = await createHarness()
  const workspace = fixture.directory
  writeChart(workspace, 'chart.png')
  addSession(fake, 'ses_prelist', [
    assistantText('msg_a1', 'Relative:\n\n![Solo](./chart.png)\n\nDone.'),
  ], { directory: workspace, title: 'Prelist', updated: 1000 })

  try {
    // No session.list and no session.create before the watch opens.
    await server.methods['session.watch']({ session_id: 'ses_prelist' }, client)
    await tick()
    client.take('history.batch') // discard the empty opening batch

    // Events without an envelope location: only the native session lookup can provide the workspace.
    await event('session.execution.started', { sessionID: 'ses_prelist' })
    await event('session.execution.succeeded', { sessionID: 'ses_prelist' })

    const settled = client.take('history.batch').flatMap(frame => frame.messages ?? [])
      .filter(message => message.message_id === 'msg_a1')
    assert.equal(settled.length, 1)
    assert.deepEqual(attachmentNames(settled[0]), ['Solo'])
    assert.ok(!settled[0].text.includes('./chart.png'))

    const page = await server.methods['session.history']({ session_id: 'ses_prelist' })
    assert.deepEqual(attachmentNames(page.messages[0]), ['Solo'])
  } finally {
    await server.close()
    rmSync(fixture.root, { recursive: true, force: true })
  }
})

test('unknown session workspace never falls back to the plugin profile directory for relative images', async () => {
  const { fixture, fake, server } = await createHarness()
  const workspace = fixture.directory
  // Decoy image inside the plugin profile/config directory: it must never become a workspace root.
  writeChart(fixture.configDir, 'chart.png')
  const absPath = join(workspace, 'abs.png')
  writeFileSync(absPath, PNG_BYTES)
  addSession(fake, 'ses_unknown', [
    assistantText('msg_a1', `Relative:\n\n![Solo](./chart.png)\n\nAbsolute:\n\n![Abs](${absPath})`),
  ], { directory: workspace, title: 'Unknown', updated: 1000 })
  fake.state.errors['session.get'] = Object.assign(new Error('session lookup unavailable'), { status: 503 })

  try {
    const page = await server.methods['session.history']({ session_id: 'ses_unknown' })
    assert.deepEqual(attachmentNames(page.messages[0]), ['Abs'])
    assert.ok(page.messages[0].text.includes('![Solo](./chart.png)'))
    assert.ok(!page.messages[0].text.includes(absPath))
  } finally {
    await server.close()
    rmSync(fixture.root, { recursive: true, force: true })
  }
})

test('session.create captures the native workspace directory for image promotion', async () => {
  const { fixture, fake, server } = await createHarness()
  const workspace = fixture.directory
  writeChart(workspace, 'chart.png')

  try {
    // Default create (no cwd) routes to the router's default workspace and returns native Session.Info.
    const created = await server.methods['session.create']({})
    assert.equal(created.disposition, 'created')
    const native = fake.state.sessions.get(created.session_id)
    assert.equal(native.location.directory, workspace)
    fake.setMessages(created.session_id, [
      assistantText('msg_a1', 'Relative:\n\n![Solo](./chart.png)\n\nDone.'),
    ])
    // Make session.get unavailable so promotion can only use the directory captured from create.
    fake.state.errors['session.get'] = Object.assign(new Error('session lookup unavailable'), { status: 503 })

    const page = await server.methods['session.history']({ session_id: created.session_id })
    assert.deepEqual(attachmentNames(page.messages[0]), ['Solo'])
  } finally {
    await server.close()
    rmSync(fixture.root, { recursive: true, force: true })
  }
})

test('session.created, session.renamed, and session.moved events populate the native workspace directory', async () => {
  const { fixture, fake, server, event } = await createHarness()
  const workspace = fixture.directory
  const moved = join(workspace, 'moved')
  mkdirSync(moved, { recursive: true })
  writeChart(workspace, 'chart.png')
  writeChart(moved, 'moved.png')
  addSession(fake, 'ses_created', [
    assistantText('msg_a1', 'Created:\n\n![Created](./chart.png)'),
  ], { directory: workspace, title: 'Created', updated: 1000 })
  addSession(fake, 'ses_renamed', [
    assistantText('msg_a2', 'Renamed:\n\n![Renamed](./chart.png)'),
  ], { directory: workspace, title: 'Renamed', updated: 1001 })
  addSession(fake, 'ses_moved', [
    assistantText('msg_a3', 'Moved:\n\n![Moved](./moved.png)'),
  ], { directory: workspace, title: 'Moved', updated: 1002 })
  // session.get is unavailable: only the event payloads/envelopes can supply the workspace.
  fake.state.errors['session.get'] = Object.assign(new Error('session lookup unavailable'), { status: 503 })

  try {
    // Native v2 session.created data is flat: { sessionID, location: { directory }, ... }.
    await event('session.created', { sessionID: 'ses_created', location: { directory: workspace }, title: 'Created' })
    // Native session.renamed data has no location; the event envelope carries location.directory.
    await server.handleEvent({
      id: 'ev_renamed',
      type: 'session.renamed',
      location: { directory: workspace },
      data: { sessionID: 'ses_renamed', title: 'Renamed' },
    }, workspace)
    // Moving a session updates the workspace used for relative image containment.
    await event('session.created', { sessionID: 'ses_moved', location: { directory: workspace }, title: 'Moved' })
    await event('session.moved', { sessionID: 'ses_moved', location: { directory: moved } })
    // Non-session events with an envelope location are ignored by workspace capture.
    await server.handleEvent({
      id: 'ev_model', type: 'model.updated', location: { directory: workspace }, data: {},
    }, workspace)

    const createdPage = await server.methods['session.history']({ session_id: 'ses_created' })
    assert.deepEqual(attachmentNames(createdPage.messages[0]), ['Created'])
    const renamedPage = await server.methods['session.history']({ session_id: 'ses_renamed' })
    assert.deepEqual(attachmentNames(renamedPage.messages[0]), ['Renamed'])
    const movedPage = await server.methods['session.history']({ session_id: 'ses_moved' })
    assert.deepEqual(attachmentNames(movedPage.messages[0]), ['Moved'])
    assert.ok(movedPage.messages[0].text.includes('Moved:'))
  } finally {
    await server.close()
    rmSync(fixture.root, { recursive: true, force: true })
  }
})

test('multi-workspace pre-list watch resolves each session against its own native location.directory', async () => {
  const fixture = await createFixture()
  const alpha = join(fixture.root, 'alpha')
  const beta = join(fixture.root, 'beta')
  mkdirSync(alpha, { recursive: true })
  mkdirSync(beta, { recursive: true })
  writeChart(alpha, 'alpha.png')
  writeChart(beta, 'beta.png')
  const fakeA = createFakeOpenCode({ directory: alpha, configDir: fixture.configDir })
  const fakeB = createFakeOpenCode({ directory: beta, configDir: fixture.configDir })
  addSession(fakeA, 'ses_alpha', [
    assistantText('msg_a', 'Alpha:\n\n![Alpha](./alpha.png)\n\nDone.'),
  ], { directory: alpha, title: 'Alpha', updated: 1000 })
  addSession(fakeB, 'ses_beta', [
    assistantText('msg_b', 'Beta:\n\n![Beta](./beta.png)\n\nDone.'),
  ], { directory: beta, title: 'Beta', updated: 2000 })
  const server = await createAppServer({
    ctx: fakeA.ctx,
    options: { transport: false, subscribeEvents: false, configDir: fixture.configDir },
  })
  const client = createTransportClient()
  try {
    // beta is registered last, so it is the router's default workspace.
    await server.addWorkspace(fakeB.ctx)
    // Both watches open before any session.list/session.create.
    await server.methods['session.watch']({ session_id: 'ses_alpha' }, client)
    await server.methods['session.watch']({ session_id: 'ses_beta' }, client)
    await new Promise(resolve => setTimeout(resolve, 0))
    client.take('history.batch') // discard empty opening batches

    for (const sessionId of ['ses_alpha', 'ses_beta']) {
      await server.handleEvent({ type: 'session.execution.started', data: { sessionID: sessionId } })
      await server.handleEvent({ type: 'session.execution.succeeded', data: { sessionID: sessionId } })
    }
    const settled = client.take('history.batch').flatMap(frame => frame.messages ?? [])
    const alphaMessage = settled.find(message => message.message_id === 'msg_a')
    const betaMessage = settled.find(message => message.message_id === 'msg_b')
    assert.ok(alphaMessage)
    assert.ok(betaMessage)
    assert.deepEqual(attachmentNames(alphaMessage), ['Alpha'])
    assert.deepEqual(attachmentNames(betaMessage), ['Beta'])
    assert.ok(!alphaMessage.text.includes('./alpha.png'))
    assert.ok(!betaMessage.text.includes('./beta.png'))

    const listed = await server.methods['session.list']({})
    const cwdById = Object.fromEntries(listed.items.map(item => [item.session_id, item.cwd]))
    assert.equal(cwdById.ses_alpha, alpha)
    assert.equal(cwdById.ses_beta, beta)
  } finally {
    await server.close()
    rmSync(fixture.root, { recursive: true, force: true })
  }
})

test('pump workspace directory seeds location-less session.created/renamed events when session.get is unavailable', async () => {
  const { fixture, fake, server } = await createHarness()
  const workspace = fixture.directory
  writeChart(workspace, 'chart.png')
  addSession(fake, 'ses_pump', [
    assistantText('msg_a1', 'Pump:\n\n![Pump](./chart.png)\n\nDone.'),
  ], { directory: workspace, title: 'Pump', updated: 1000 })
  addSession(fake, 'ses_pump_renamed', [
    assistantText('msg_a2', 'PumpRenamed:\n\n![PumpRenamed](./chart.png)\n\nDone.'),
  ], { directory: workspace, title: 'Pump Renamed', updated: 1001 })
  fake.state.errors['session.get'] = Object.assign(new Error('session lookup unavailable'), { status: 503 })

  try {
    // Exactly the pump path: no envelope location and no data location; the
    // owning workspaceDir is only the second argument to server.handleEvent.
    await server.handleEvent({
      id: 'ev_pump_created',
      type: 'session.created',
      data: { sessionID: 'ses_pump', title: 'Pump' },
    }, workspace)
    await server.handleEvent({
      id: 'ev_pump_renamed',
      type: 'session.renamed',
      data: { sessionID: 'ses_pump_renamed', title: 'Pump Renamed' },
    }, workspace)

    const createdPage = await server.methods['session.history']({ session_id: 'ses_pump' })
    assert.deepEqual(attachmentNames(createdPage.messages[0]), ['Pump'])
    assert.ok(!createdPage.messages[0].text.includes('./chart.png'))
    const renamedPage = await server.methods['session.history']({ session_id: 'ses_pump_renamed' })
    assert.deepEqual(attachmentNames(renamedPage.messages[0]), ['PumpRenamed'])
    assert.ok(!renamedPage.messages[0].text.includes('./chart.png'))
  } finally {
    await server.close()
    rmSync(fixture.root, { recursive: true, force: true })
  }
})
