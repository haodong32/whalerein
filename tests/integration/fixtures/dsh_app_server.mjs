// Local client for live DSH App Server acceptance. Logs only public test facts.
//
// This fixture is a *consumer contract test* for the WhaleRein App Server
// Protocol v1 wire: it validates the mandatory handshake, the normalized
// history/list/state records and the RFC v1 watch notifications instead of the
// retired native DSH journal events.
import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import { once } from 'node:events'
import { readFileSync } from 'node:fs'
import { lstat, readdir, realpath, writeFile } from 'node:fs/promises'
import net from 'node:net'
import { isAbsolute, resolve } from 'node:path'
import { createInterface } from 'node:readline'
import { setTimeout as delay } from 'node:timers/promises'
import { pathToFileURL } from 'node:url'

const PROTOCOL_VERSION = 1
const PRODUCT = 'dsh'
const DISPLAY_NAME = 'DSH'
const PROJECTION = 'whalerein/app-server/v1'
// `session.message_reply` reports the native projection that produced the
// correlation facts, which is the DSH projection id (contract §2.4).
const REPLY_PROJECTION = 'whalerein/dsh/v1'
const PROFILE_ID = /^[a-f0-9]{32,64}$/
const INCARNATION_ID = /^[a-f0-9]{16,64}$/
const MESSAGE_ROLES = new Set(['user', 'assistant', 'tool', 'notice'])
const NOTICE_CATEGORIES = new Set([
  'unspecified', 'retry', 'max_output', 'compaction', 'command', 'context', 'omission',
  'unsupported_content', 'turn',
])
const NOTICE_STATES = new Set([
  'unspecified', 'scheduled', 'started', 'cancelled', 'completed', 'failed', 'reached',
])
const TOOL_STAGES = new Set(['preparation', 'execution', 'progress', 'settlement'])
const TOOL_OUTCOMES = new Set(['unspecified', 'succeeded', 'failed', 'interrupted', 'unknown'])
const WAIT_INPUTS = new Set(['approval', 'question', 'other'])
const REPLY_STATES = new Set(['committed', 'uncertain', 'pending', 'input_required'])

// Fenced (write) methods must carry the live incarnation. The probe sends the
// value the contract requires so a missing/stale fence is exercised explicitly
// rather than masked by a permissive server.
const FENCED_METHODS = new Set([
  'session.create', 'session.fork', 'session.send', 'session.cancel',
  'session.wait', 'session.cancel_wait', 'model.select', 'queue.update',
  'approval.decide', 'question.answer', 'question.cancel', 'question.abort_answer',
])

const isObject = value => value !== null && typeof value === 'object' && !Array.isArray(value)
const isText = value => typeof value === 'string' && value.length > 0
const isInteger = value => Number.isSafeInteger(value)
const isOptionalInteger = value => value === undefined || isInteger(value)
const isOptionalText = value => value === undefined || typeof value === 'string'

export function assertMessage(message) {
  assert.ok(isObject(message), 'History messages must be objects')
  assert.ok(isText(message.message_id), 'A history message needs a message_id')
  assert.ok(MESSAGE_ROLES.has(message.role), `Unsupported normalized message role: ${message.role}`)
  assert.ok(isInteger(message.authored_at_unix_ms), 'authored_at_unix_ms must be epoch milliseconds')
  assert.equal(typeof message.text, 'string')
  assert.ok(isOptionalText(message.origin_attempt))
  assert.ok(isOptionalText(message.delivery_id))
  if (message.blocks === undefined) return
  assert.ok(Array.isArray(message.blocks))
  for (const block of message.blocks) assertBlock(block)
}

function assertAttachment(attachment) {
  assert.ok(isObject(attachment), 'Attachment blocks must be objects')
  assert.ok(isText(attachment.media_type), 'An attachment block needs a media_type')
  assert.equal(typeof attachment.name, 'string')
  assert.ok(isInteger(attachment.size) && attachment.size >= 0)
  assert.equal(typeof attachment.available, 'boolean')
  if (attachment.native === null || attachment.native === undefined) return
  const native = attachment.native
  assert.ok(isObject(native))
  assert.ok(isText(native.attachment_id), 'A native attachment ref needs an attachment_id')
  assert.ok(isText(native.media_type), 'A native attachment ref needs a media_type')
  assert.ok(isOptionalInteger(native.width))
  assert.ok(isOptionalInteger(native.height))
  assert.ok(isOptionalInteger(native.bytes))
  assert.ok(isOptionalText(native.name))
}

function assertBlock(block) {
  assert.ok(isObject(block), 'History blocks must be objects')
  switch (block.type) {
    case 'text':
    case 'reasoning':
      assert.equal(typeof block.text, 'string')
      return
    case 'tool_activity':
      assert.ok(isText(block.call_id), 'Tool activity needs a call_id')
      assert.equal(typeof block.name, 'string')
      assert.ok(isOptionalText(block.summary))
      assert.ok(isOptionalText(block.progress))
      assert.ok(Array.isArray(block.stages) && block.stages.every(stage => TOOL_STAGES.has(stage)))
      assert.ok(TOOL_OUTCOMES.has(block.outcome), `Unsupported tool outcome: ${block.outcome}`)
      assert.ok(isOptionalText(block.failure_code))
      if (block.questions !== undefined) {
        assert.ok(Array.isArray(block.questions))
        for (const question of block.questions) {
          assert.ok(isText(question.id) && typeof question.question === 'string')
          assert.ok(isOptionalText(question.header))
          assert.ok(Array.isArray(question.options) && question.options.every(option => typeof option === 'string'))
          assert.equal(typeof question.multi_select, 'boolean')
        }
      }
      if (block.result !== undefined) {
        assert.ok(Array.isArray(block.result))
        for (const part of block.result) {
          if (part.type === 'text') {
            assert.equal(typeof part.text, 'string')
            continue
          }
          assert.equal(part.type, 'attachment')
          assertAttachment(part)
        }
      }
      return
    case 'notice':
      assert.ok(NOTICE_CATEGORIES.has(block.category), `Unsupported notice category: ${block.category}`)
      assert.ok(NOTICE_STATES.has(block.state), `Unsupported notice state: ${block.state}`)
      assert.ok(isOptionalText(block.summary))
      return
    case 'attachment':
      assertAttachment(block)
      return
    default:
      assert.fail(`Unsupported normalized history block: ${block.type}`)
  }
}

export function assertHistoryBatch(params) {
  assert.ok(isObject(params))
  assert.ok(isText(params.watch_id))
  assert.ok(isText(params.session_id))
  assert.ok(isText(params.cursor), 'history.batch must carry a source cursor')
  assert.ok(isOptionalText(params.from))
  assert.ok(Array.isArray(params.messages))
  for (const message of params.messages) assertMessage(message)
}

function assertLiveUpdate(params) {
  assert.ok(isObject(params))
  assert.ok(isText(params.watch_id))
  assert.ok(isText(params.session_id))
  assert.ok(isText(params.attempt), 'A live frame must name its attempt')
}

const VALIDATORS = {
  'history.batch': assertHistoryBatch,
  'history.reset': params => {
    assert.ok(isText(params.watch_id) && isText(params.session_id))
    assert.ok(isText(params.reason))
  },
  'live.started': params => {
    assertLiveUpdate(params)
    assert.ok(isInteger(params.turn) && isInteger(params.step))
  },
  'live.delta': params => {
    assertLiveUpdate(params)
    assert.ok(isText(params.block_id))
    assert.ok(params.kind === 'text' || params.kind === 'reasoning')
    assert.equal(typeof params.text, 'string')
  },
  'live.reset': params => {
    assertLiveUpdate(params)
    assert.ok(isText(params.block_id))
    assert.ok(params.kind === 'text' || params.kind === 'reasoning')
    assert.equal(typeof params.text, 'string')
  },
  'live.ended': params => {
    assertLiveUpdate(params)
    assert.equal(typeof params.committed, 'boolean')
    assert.ok(isOptionalInteger(params.committed_seq))
  },
  run_phase: params => {
    assert.ok(isText(params.watch_id) && isText(params.session_id))
    assert.equal(typeof params.running, 'boolean')
  },
  'session.gap': params => {
    assert.ok(isText(params.watch_id) && isText(params.session_id))
    assert.ok(isText(params.reason))
    assert.ok(isOptionalInteger(params.latest_seq))
  },
  'session.activity': params => {
    assert.ok(isText(params.watch_id) && isText(params.session_id))
    assert.ok(['turn_started', 'turn_ended', 'questions_changed'].includes(params.kind))
  },
  'questions.changed': params => {
    assert.ok(isText(params.session_id))
    assert.ok(isOptionalText(params.watch_id))
  },
  'approval.changed': params => {
    assert.ok(isText(params.subscription_id))
    assert.ok(isText(params.kind))
    assert.ok(isObject(params.approval))
  },
}

export function validateNotification(method, params) {
  const validate = VALIDATORS[method]
  if (validate !== undefined) validate(params)
  return params
}

function assertSessionSummary(item) {
  assert.ok(isObject(item), 'Session summaries must be objects')
  assert.ok(isText(item.session_id), 'A session summary needs a session_id')
  assert.equal(typeof item.title, 'string', 'A session summary needs a normalized title')
  assert.ok(isOptionalText(item.cwd))
  assert.ok(isInteger(item.updated_at_unix_ms), 'A session summary needs updated_at_unix_ms')
  assert.equal(typeof item.running, 'boolean')
  assert.ok(isInteger(item.queued_prompts) && item.queued_prompts >= 0)
  assert.equal(typeof item.archived, 'boolean')
  assert.equal(typeof item.needs_confirmation, 'boolean')
}

function assertSessionList(result) {
  assert.ok(Array.isArray(result.items))
  for (const item of result.items) assertSessionSummary(item)
  assert.ok(isOptionalText(result.next_cursor))
  assert.equal(typeof result.complete, 'boolean')
}

function assertSessionState(result) {
  const state = result?.state
  assert.ok(isObject(state), 'session.state must return a state object')
  assert.equal(typeof state.running, 'boolean')
  assert.equal(typeof state.active, 'boolean')
  assert.ok(['running', 'idle', 'inactive'].includes(state.phase), `Unsupported session phase: ${state.phase}`)
  assert.ok(isOptionalText(state.turn_id))
}

function assertWaitState(result) {
  const state = result?.state
  assert.ok(isObject(state), 'session.wait_state must return a state object')
  assert.equal(typeof state.active, 'boolean')
  assert.equal(typeof state.running, 'boolean')
  assert.equal(typeof state.queue_available, 'boolean')
  assert.ok(Array.isArray(state.pending_input) && state.pending_input.every(kind => WAIT_INPUTS.has(kind)))
}

function assertHistoryResult(result) {
  assert.ok(Array.isArray(result.messages), 'session.history must return normalized messages')
  for (const message of result.messages) assertMessage(message)
  assert.ok(isOptionalInteger(result.head_seq))
  assert.ok(isOptionalText(result.next_cursor))
  assert.equal(typeof result.has_more, 'boolean')
  assert.equal(result.projection_id, PROJECTION)
}

// Normalized result shapes the probe itself consumes. Asserting them here keeps
// the fixture a consumer contract test rather than a payload passthrough.
const RESULT_VALIDATORS = {
  'session.list': assertSessionList,
  'session.state': assertSessionState,
  'session.wait_state': assertWaitState,
  'session.history': assertHistoryResult,
}

export async function connectAppServer(endpoint) {
  const socket = net.createConnection(endpoint)
  socket.setTimeout(10_000, () => socket.destroy())
  try {
    await once(socket, 'connect')
    const reader = createInterface({ input: socket })
    const lines = reader[Symbol.asyncIterator]()
    let nextId = 0
    const received = []
    async function frameFor(criteria) {
      const index = received.findIndex(criteria)
      if (index >= 0) return received.splice(index, 1)[0]
      for (let line = await lines.next(); !line.done; line = await lines.next()) {
        const frame = JSON.parse(line.value)
        assert.equal(frame.jsonrpc, '2.0')
        if (criteria(frame)) return frame
        if (received.length >= 512) throw new Error('Fixture notification limit exceeded')
        received.push(frame)
      }
      throw new Error('DSH App Server closed during a fixture assertion')
    }
    return {
      beginRequest(method, params = {}) {
        const id = ++nextId
        socket.write(JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n')
        return async () => {
          const frame = await frameFor(value => value.id === id)
          if (frame.error) {
            throw Object.assign(new Error(`${method} failed (${frame.error.code})`), { code: frame.error.code })
          }
          return frame.result
        }
      },
      request(method, params) {
        return this.beginRequest(method, params)()
      },
      async notification(method, predicate) {
        const frame = await frameFor(value => value.method === method && predicate(value.params))
        return validateNotification(method, frame.params)
      },
      close() {
        // A local socket destroy need not emit `end` on the input. Close the
        // reader explicitly so a cancelled fixture request wakes immediately.
        reader.close()
        socket.destroy()
      },
    }
  } catch (error) {
    socket.destroy()
    throw error
  }
}

function validateHandshake(identity) {
  assert.equal(identity.protocol_version, PROTOCOL_VERSION)
  assert.equal(identity.product, PRODUCT, 'The App Server must identify its product')
  assert.equal(identity.display_name, DISPLAY_NAME)
  assert.equal(identity.projection, PROJECTION, 'The App Server must declare the RFC v1 projection')
  assert.ok(isText(identity.server_version), 'The App Server must report its bundled version')
  assert.match(identity.profile_id, PROFILE_ID)
  assert.ok(isText(identity.profile_dir) && isAbsolute(identity.profile_dir))
  assert.ok(isText(identity.home_dir) && isAbsolute(identity.home_dir), 'initialize must report home_dir')
  assert.ok(isText(identity.profile))
  assert.match(identity.incarnation_id, INCARNATION_ID)
  assert.ok(Array.isArray(identity.capabilities) && identity.capabilities.every(isText))
  assert.ok(isObject(identity.features), 'initialize must report feature flags')
  for (const feature of ['live_text', 'live_reasoning', 'tool_activity', 'conversation_notices', 'attachments']) {
    assert.equal(typeof identity.features[feature], 'boolean', `initialize.features.${feature} must be a boolean`)
  }
  return identity
}


function assertCapability(identity, method) {
  assert.ok(identity.capabilities.includes(method), `The App Server did not advertise ${method}`)
}

const initialize = async client => validateHandshake(await client.request('initialize', {
  client: { name: 'whalerein-e2e', version: '1' },
  protocol_version: 1,
}))

export async function liveProfiles(directory, profile) {
  assert.ok(directory, 'DSH_APP_SERVER_RUN_DIR is required')
  const parent = await lstat(directory)
  assert.ok(parent.isDirectory(), 'Runtime directory must be a real directory')
  assert.equal(parent.mode & 0o777, 0o700)
  assert.equal(parent.uid, process.getuid())
  const expectedHome = process.env.DSH_HOME ? await realpath(process.env.DSH_HOME) : undefined
  const results = []
  for (const entry of await readdir(directory, { withFileTypes: true })) {
    if (!entry.isSocket() || !entry.name.endsWith('.sock')) continue
    const endpoint = resolve(directory, entry.name)
    let client
    try {
      const stat = await lstat(endpoint)
      assert.equal(stat.mode & 0o777, 0o600)
      assert.equal(stat.uid, process.getuid())
      client = await connectAppServer(endpoint)
      const identity = await initialize(client)
      if (identity.profile !== profile) continue
      assert.match(identity.home_dir, /^\//, 'home_dir must be an absolute path')
      if (expectedHome !== undefined) assert.equal(identity.home_dir, expectedHome)
      const ping = await client.request('ping')
      assert.equal(ping.ok, true)
      assert.equal(ping.incarnation_id, identity.incarnation_id)
      const inventory = await client.request('session.list', { limit: 1, summary_only: true })
      assertSessionList(inventory)
      results.push({ endpoint, profile_id: identity.profile_id, incarnation_id: identity.incarnation_id })
    } catch (error) {
      if (!['ENOENT', 'ECONNREFUSED'].includes(error.code)) throw error
    } finally {
      client?.close()
    }
  }
  return results
}

function messageText(message) {
  if (Array.isArray(message.blocks)) {
    const text = message.blocks
      .filter(block => block.type === 'text' && typeof block.text === 'string')
      .map(block => block.text)
      .join('')
    if (text.length > 0) return text
  }
  return typeof message.text === 'string' ? message.text : ''
}

function attachmentBlocks(message) {
  return Array.isArray(message.blocks)
    ? message.blocks.filter(block => block.type === 'attachment')
    : []
}

/**
 * Translate a normalized `NativeAttachmentRef` (snake_case) into the native
 * descriptor `attachment.open` accepts, mirroring the Host adapter's
 * `open_attachment` mapping. A descriptor that already carries the native
 * spelling passes through unchanged.
 */
export function wireAttachmentRef(reference) {
  assert.ok(isObject(reference), 'attachment_ref must be an object')
  if (isText(reference.attachmentId)) return { ...reference }
  assert.ok(isText(reference.attachment_id), 'attachment_ref needs an attachment_id')
  const native = { attachmentId: reference.attachment_id, mediaType: reference.media_type }
  for (const [from, to] of [['width', 'width'], ['height', 'height'], ['bytes', 'bytes'], ['name', 'name']]) {
    if (reference[from] !== undefined && reference[from] !== null) native[to] = reference[from]
  }
  return native
}

function fence(identity, params) {
  return { ...params, expected_incarnation_id: identity.incarnation_id }
}

async function watchSession(client, identity, session_id) {
  assertCapability(identity, 'session.watch')
  const opened = await client.request('session.watch', { session_id })
  assert.ok(isText(opened.watch_id))
  assert.ok(isInteger(opened.baseline_seq))
  assert.ok(isText(opened.live_epoch))
  return opened
}

async function checkAttachment(client, session_id, watch_id) {
  const batch = await client.notification('history.batch', value =>
    value.watch_id === watch_id && value.messages.some(message =>
      attachmentBlocks(message).some(block => block.native)))
  const block = batch.messages.flatMap(attachmentBlocks).find(candidate =>
    candidate.native && !candidate.media_type.startsWith('image/'))
  assert.ok(block, 'Native tool result should contain the fixture file')
  const { handle, size, name } = await client.request('attachment.open', {
    session_id, attachment_ref: wireAttachmentRef(block.native),
  })
  assert.equal(size, 10 * 1024 * 1024)
  assert.equal(name, 'dsh-app-server-fixture.bin')
  const hash = createHash('sha256')
  const expected = Buffer.alloc(1024 * 1024, 0x1a)
  for (let offset = 0; offset < size; offset += expected.length) {
    const chunk = await client.request('attachment.pull', { handle, offset })
    assert.equal(chunk.offset, offset)
    assert.equal(chunk.length, expected.length)
    assert.equal(chunk.final, offset + expected.length === size)
    const bytes = Buffer.from(chunk.data_base64, 'base64')
    assert.equal(bytes.equals(expected), true)
    hash.update(bytes)
    if (offset === 0) {
      const replayed = await client.request('attachment.pull', { handle, offset })
      assert.equal(replayed.offset, 0)
      assert.equal(replayed.data_base64 === chunk.data_base64, true)
    }
    if (chunk.final) {
      assert.equal(chunk.total_size, size)
      assert.equal(chunk.sha256_hex, hash.digest('hex'))
    }
  }
  assert.equal((await client.request('attachment.close', { handle })).ok, true)
}

async function exercise(endpoint, cwd) {
  const left = await connectAppServer(endpoint)
  let right
  try {
    right = await connectAppServer(endpoint)
    const [leftIdentity, rightIdentity] = await Promise.all([initialize(left), initialize(right)])
    assert.equal(rightIdentity.incarnation_id, leftIdentity.incarnation_id)
    const created = await left.request('session.create', fence(leftIdentity, { cwd }))
    const { session_id } = created
    assert.ok(session_id)
    const initial = await left.request('session.list')
    assert.ok(initial.items.some(item => item.session_id === session_id))
    const { watch_id } = await watchSession(left, leftIdentity, session_id)
    const [{ subscription_id: leftId }, { subscription_id: rightId }] = await Promise.all([
      left.request('approval.subscribe', { session_id }),
      right.request('approval.subscribe', { session_id }),
    ])

    // Writes are fenced: a missing incarnation is invalid input and a stale one
    // is rejected before the native mutation runs.
    await assert.rejects(left.request('session.send', {
      session_id, content: 'Missing fixture incarnation.',
    }), { code: -32602 })
    await assert.rejects(left.request('session.send', {
      session_id, content: 'Stale fixture.', expected_incarnation_id: 'stale-fixture-incarnation',
    }), { code: -32010 })
    const send = fence(leftIdentity, {
      session_id, content: 'App Server approval fixture.', client_request_id: 'exercise-approval-send',
    })
    const sent = await left.request('session.send', send)
    assert.equal(sent.outcome, 'accepted')
    // A repeated client_request_id replays the definite admission once.
    const replayed = await left.request('session.send', send)
    assert.equal(replayed.outcome, 'accepted')
    assert.equal(replayed.replayed, true)
    assert.equal(replayed.message_id, sent.message_id)
    await left.notification('run_phase', value =>
      value.watch_id === watch_id && value.running === true)
    const [asked] = await Promise.all([
      left.notification('approval.changed', value => value.subscription_id === leftId && value.kind === 'asked'),
      right.notification('approval.changed', value => value.subscription_id === rightId && value.kind === 'asked'),
    ])

    const queued = await left.request('session.send', fence(leftIdentity, {
      session_id, content: 'App Server queue fixture.',
    }))
    assert.equal(queued.outcome, 'accepted')
    const queue = await left.request('queue.read', { session_id })
    assert.equal(queue.items.length, 1)
    const updated = await left.request('queue.update', fence(leftIdentity, {
      session_id, item_id: queue.items[0].id, op: 'remove', expected_version: queue.version,
    }))
    assert.equal(updated.outcome, 'accepted')
    assert.deepEqual(updated.items, [])
    assert.notEqual(updated.version, queue.version)

    const { approval_id, guard, version } = asked.approval
    const approval = fence(leftIdentity, { approval_id, guard, version, decision: 'approve' })
    const decisions = await Promise.all([
      left.request('approval.decide', approval), right.request('approval.decide', approval),
    ])
    assert.deepEqual(decisions.map(decision => decision.outcome).sort(), ['already_resolved', 'confirmed'])
    await Promise.all([
      left.notification('approval.changed', value => value.subscription_id === leftId && value.kind === 'resolved'),
      right.notification('approval.changed', value => value.subscription_id === rightId && value.kind === 'resolved'),
    ])
    await checkAttachment(left, session_id, watch_id)
    assert.equal((await left.request('session.unwatch', { watch_id })).ok, true)
  } finally {
    left.close()
    right?.close()
  }
}

async function createPreferred(endpoint, preferredSessionId, clientCount) {
  assert.ok(clientCount === 1 || clientCount === 2)
  const clients = []
  try {
    for (let index = 0; index < clientCount; index++) {
      clients.push(await connectAppServer(endpoint))
    }
    const identities = await Promise.all(clients.map(initialize))
    const sessionIds = await Promise.all(clients.map(async (client, index) => {
      const result = await client.request('session.create', fence(identities[index], {
        preferred_session_id: preferredSessionId,
      }))
      return result.session_id
    }))
    const { state } = await clients[0].request('session.state', { session_id: preferredSessionId })
    assert.equal(state.running, false)
    assert.ok(['running', 'idle', 'inactive'].includes(state.phase))
    const [{ profile_id, incarnation_id }] = identities
    return { profile_id, incarnation_id, session_ids: sessionIds }
  } finally {
    for (const client of clients) client.close()
  }
}

async function readAttachment(client, { session_id, attachment_ref, chunk_bytes = 7 }) {
  const { handle, size, media_type } = await client.request('attachment.open', {
    session_id, attachment_ref: wireAttachmentRef(attachment_ref),
  })
  const hash = createHash('sha256')
  let offset = 0
  let chunks = 0
  try {
    for (;;) {
      const chunk = await client.request('attachment.pull', { handle, offset, max_bytes: chunk_bytes })
      assert.equal(chunk.offset, offset)
      const bytes = Buffer.from(chunk.data_base64, 'base64')
      assert.equal(bytes.length, chunk.length)
      assert.ok(bytes.length <= chunk_bytes)
      hash.update(bytes)
      offset += bytes.length
      if (bytes.length > 0) chunks++
      if (chunk.final) {
        const digest = hash.digest('hex')
        assert.equal(chunk.total_size, size)
        assert.equal(offset, size)
        assert.equal(chunk.sha256_hex, digest)
        return { bytes: offset, media_type, chunks, digest }
      }
      assert.ok(bytes.length > 0 && offset <= size)
    }
  } finally {
    await client.request('attachment.close', { handle })
  }
}

async function sourceTurns(client, identity, { session_id, turns, label }) {
  assert.ok(Number.isInteger(turns) && turns > 0 && turns <= 520)
  for (let turn = 0; turn < turns; turn++) {
    const receipt = await client.request('session.send', fence(identity, {
      session_id, request_id: `fixture-${label}-${turn}`, content: `${label} ${turn}`,
    }))
    assert.equal(receipt.outcome, 'accepted')
    const settled = await client.request('session.wait', fence(identity, {
      session_id, timeout_ms: 9_000, limit: 1,
    }))
    assert.equal(settled.reason, 'idle')
    assert.equal(settled.state.running, false)
  }
  return { turns }
}

async function historyFacts(client, { session_id, limit, through_seq, pages = 1 }) {
  assert.ok(Number.isInteger(pages) && pages > 0 && pages <= 100)
  let head = through_seq
  let cursor
  let records = 0
  let oldest = null
  let newest = null
  let max_page_bytes = 0
  let staged_bytes = 0
  let count = 0
  const seen = new Set()
  for (; count < pages; count++) {
    const params = { session_id, limit }
    if (head !== undefined) params.through_seq = head
    if (cursor !== undefined) params.cursor = cursor
    const page = await client.request('session.history', params)
    head ??= page.head_seq
    assert.equal(page.head_seq, head)
    assert.equal(page.projection_id, PROJECTION)
    const messages = page.messages
    assert.ok(Array.isArray(messages))
    for (const message of messages) {
      assertMessage(message)
      assert.equal(seen.has(message.message_id), false, 'A history page repeated a message id')
      seen.add(message.message_id)
    }
    if (messages.length) {
      newest ??= messages.at(-1).message_id
      oldest = messages[0].message_id
      records += messages.length
    }
    // The normalized limit counts messages. Bound staging by encoded frame
    // size so a page always fits one transport frame.
    const bytes = Buffer.byteLength(JSON.stringify(page))
    assert.ok(bytes < 8 * 1024 * 1024)
    staged_bytes += bytes
    max_page_bytes = Math.max(max_page_bytes, bytes)
    cursor = page.next_cursor
    assert.equal(Boolean(cursor), page.has_more)
    if (!page.has_more) break
  }
  return { head, records, oldest, newest, staged_bytes, max_page_bytes,
    pages: Math.min(pages, count + 1), complete: !cursor }
}

async function cancelHistory(client, params) {
  const counters = process.env.WHALEREIN_FIXTURE_SOURCE_COUNTERS
  const observed = (entry) => readFileSync(counters, 'utf8').split('\n').includes(entry)
  async function awaitEvent(entry) {
    for (let retry = 0; !observed(entry); retry++) {
      assert.ok(retry < 200, 'native history probe did not record its stage')
      await delay(20)
    }
  }
  const pending = client.beginRequest('session.history', params)
  await awaitEvent('history-held')
  client.close()
  await assert.rejects(pending())
  await awaitEvent('history-aborted')
  return { aborted: true }
}

async function watchAssistantFacts(client, identity, { session_id, ready }) {
  const { watch_id } = await watchSession(client, identity, session_id)
  // The watch response is returned only after the source baseline is pinned,
  // so the RFC v1 watch is established at this point (the opening snapshot has
  // no messages; history always travels over `session.history`).
  await writeFile(ready, '', { flag: 'wx', mode: 0o600 })
  const batch = await client.notification('history.batch', value =>
    value.watch_id === watch_id && value.messages.some(message =>
      message.role === 'assistant' && messageText(message).length > 0))
  const message = batch.messages
    .filter(candidate => candidate.role === 'assistant')
    .sort((left, right) => messageText(right).length - messageText(left).length)[0]
  const text = messageText(message)
  return { bytes: Buffer.byteLength(text), sha256: createHash('sha256').update(text).digest('hex') }
}

async function messageReply(client, identity, { session_id, submitted_message_id }) {
  assertCapability(identity, 'session.message_reply')
  const result = await client.request('session.message_reply', { session_id, submitted_message_id })
  assert.ok(REPLY_STATES.has(result?.state), `Unsupported message_reply state: ${result?.state}`)
  if (result.state === 'committed') {
    assert.ok(isText(result.message_id), 'A committed reply must name the committed message')
    assert.match(result.source_locator, /^dsh:seq:\d+$/, 'A committed reply must carry its source locator')
    assert.equal(result.projection_id, REPLY_PROJECTION)
  }
  if (result.state === 'input_required') {
    assert.ok(Array.isArray(result.kinds) && result.kinds.every(kind => WAIT_INPUTS.has(kind)))
  }
  return result
}

async function sendDedupe(client, identity, { session_id, content, client_request_id }) {
  const params = fence(identity, { session_id, content, client_request_id })
  const sent = await client.request('session.send', params)
  assert.equal(sent.outcome, 'accepted')
  const replayed = await client.request('session.send', params)
  assert.equal(replayed.outcome, 'accepted')
  assert.equal(replayed.replayed, true, 'A repeated client_request_id must replay the cached result')
  assert.equal(replayed.message_id, sent.message_id)
  let mismatch
  try {
    await client.request('session.send', { ...params, content: `${content} (different payload)` })
  } catch (error) {
    mismatch = error.code
  }
  assert.equal(mismatch, -32005, 'A reused client_request_id with a different payload must be rejected')
  return { outcome: 'accepted', replayed: true, mismatch, message_id: sent.message_id }
}

async function bulkRequest(client, { target: method, params }) {
  const chunkSize = 2 * 1024 * 1024
  const bytes = Buffer.from(JSON.stringify(params))
  let reply
  if (bytes.length <= 4 * 1024 * 1024) {
    reply = await client.request('bulk.exec', { method, params })
  } else {
    const { id } = await client.request('bulk.open', { method, size: bytes.length })
    try {
      for (let offset = 0; offset < bytes.length; offset += chunkSize) {
        const chunk = bytes.subarray(offset, offset + chunkSize)
        const progress = await client.request('bulk.write', { id, offset, data: chunk.toString('base64') })
        assert.equal(progress.offset, offset + chunk.length)
      }
      reply = await client.request('bulk.exec', { id })
    } finally {
      await client.request('bulk.close', { id })
    }
  }
  if (Object.hasOwn(reply, 'result')) return reply.result
  const chunks = []
  try {
    for (let offset = 0; offset < reply.size; offset += chunkSize) {
      const part = await client.request('bulk.read', { id: reply.id, offset })
      const chunk = Buffer.from(part.data, 'base64')
      assert.equal(chunk.length, Math.min(chunkSize, reply.size - offset))
      chunks.push(chunk)
    }
    return JSON.parse(Buffer.concat(chunks).toString('utf8'))
  } finally {
    await client.request('bulk.close', { id: reply.id })
  }
}

async function request(endpoint, method, params) {
  const client = await connectAppServer(endpoint)
  try {
    const identity = await initialize(client)
    if (method === 'fixture.bulk') return await bulkRequest(client, params)
    if (method === 'fixture.identity') {
      return {
        pid: identity.pid ?? null,
        dsh_version: identity.dsh_version ?? identity.product_version ?? null,
        server_version: identity.server_version,
      }
    }
    if (method === 'fixture.watch-assistant-facts') return await watchAssistantFacts(client, identity, params)
    if (method === 'fixture.source-turns') return await sourceTurns(client, identity, params)
    if (method === 'fixture.history-facts') return await historyFacts(client, params)
    if (method === 'fixture.cancel-history') return await cancelHistory(client, params)
    if (method === 'fixture.read-attachment') return await readAttachment(client, params)
    if (method === 'fixture.message-reply') return await messageReply(client, identity, params)
    if (method === 'fixture.send-dedupe') return await sendDedupe(client, identity, params)
    if (method === 'fixture.cancel-wait') {
      const foreign = await connectAppServer(endpoint)
      const { await_output: output, ...wait } = params
      const target = fence(identity, wait)
      try {
        await initialize(foreign)
        const result = client.beginRequest('session.wait', { ...target, timeout_ms: 3_000 })
        const isolated = await foreign.request('session.cancel_wait', target)
        if (output) {
          const marker = process.env.WHALEREIN_FIXTURE_WAIT_PROBE + '.output-entered'
          for (let retry = 0;; retry++) {
            if (await lstat(marker).catch(() => null)) break
            assert.ok(retry < 100, 'native wait never entered output materialization')
            await delay(20)
          }
        }
        const own = await client.request('session.cancel_wait', target)
        const aborted = await result().then(() => false, error => error.code === -32012)
        return { isolated: isolated.outcome === 'not_pending', cancelled: own.outcome === 'cancelled', aborted }
      } finally {
        foreign.close()
      }
    }
    const result = await client.request(method, FENCED_METHODS.has(method) ? fence(identity, params) : params)
    RESULT_VALIDATORS[method]?.(result)
    return result
  } finally {
    client.close()
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  try {
    const results = await liveProfiles(process.env.DSH_APP_SERVER_RUN_DIR, process.argv[2])
    if (process.argv[3] === 'exercise') {
      assert.equal(results.length, 1)
      await exercise(results[0].endpoint, process.argv[4])
    } else if (process.argv[3] === 'create-preferred') {
      assert.equal(results.length, 1)
      const created = await createPreferred(results[0].endpoint, process.argv[4], Number(process.argv[5]))
      process.stdout.write(JSON.stringify(created) + '\n')
    } else if (process.argv[3] === 'request') {
      assert.equal(results.length, 1)
      const { method, params } = JSON.parse(readFileSync(0, 'utf8'))
      const result = await request(results[0].endpoint, method, params)
      process.stdout.write(JSON.stringify(result) + '\n')
    } else if (results.length !== Number(process.argv[3])) {
      process.exitCode = 1
    } else {
      process.stdout.write(JSON.stringify(results.map(({ profile_id, incarnation_id }) =>
        ({ profile_id, incarnation_id }))) + '\n')
    }
  } catch (error) {
    process.stderr.write(`DSH App Server probe failed: ${error.code ?? error.name} at ${error.stack?.split('\n')[1]?.trim() ?? 'startup'}\n`)
    process.exitCode = 1
  }
}
