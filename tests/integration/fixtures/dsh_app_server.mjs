// Local client for live DSH App Server acceptance. Logs only public test facts.
import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import { once } from 'node:events'
import { readFileSync } from 'node:fs'
import { lstat, readdir, realpath, writeFile } from 'node:fs/promises'
import net from 'node:net'
import { resolve } from 'node:path'
import { createInterface } from 'node:readline'
import { setTimeout as delay } from 'node:timers/promises'
import { pathToFileURL } from 'node:url'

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
        return (await frameFor(value => value.method === method && predicate(value.params))).params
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

const initialize = client => client.request('initialize', {
  client: { name: 'whalerein-e2e', version: '1' },
  protocol_version: 1,
})

export async function liveProfiles(directory, profile) {
  assert.ok(directory, 'DSH_APP_SERVER_RUN_DIR is required')
  const parent = await lstat(directory)
  assert.ok(parent.isDirectory(), 'Runtime directory must be a real directory')
  assert.equal(parent.mode & 0o777, 0o700)
  assert.equal(parent.uid, process.getuid())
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
      assert.equal(identity.protocol_version, 1)
      assert.ok(identity.profile_id)
      assert.ok(identity.incarnation_id)
      assert.ok(Array.isArray(identity.capabilities))
      if (identity.profile !== profile) continue
      if (process.env.DSH_HOME) {
        assert.equal(identity.dsh_home, await realpath(process.env.DSH_HOME))
      }
      const ping = await client.request('ping')
      assert.equal(ping.ok, true)
      assert.equal(ping.incarnation_id, identity.incarnation_id)
      const inventory = await client.request('session.list', { limit: 1, summary_only: true })
      assert.ok(Array.isArray(inventory.items))
      assert.equal(typeof inventory.complete, 'boolean')
      results.push({ endpoint, profile_id: identity.profile_id, incarnation_id: identity.incarnation_id })
    } catch (error) {
      if (!['ENOENT', 'ECONNREFUSED'].includes(error.code)) throw error
    } finally {
      client?.close()
    }
  }
  return results
}

async function checkAttachment(client, session_id, watch_id) {
  const result = await client.notification('session.event', value =>
    value.watch_id === watch_id && value.event?.event?.type === 'tool/result')
  const attachment_ref = result.event.event.data.message.content.find(part => part.type === 'file')?.attachment
  assert.ok(attachment_ref, 'Native tool result should contain the fixture file')
  const { handle, size, name } = await client.request('attachment.open', { session_id, attachment_ref })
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
    const [{ incarnation_id: expected_incarnation_id }] = await Promise.all([
      initialize(left), initialize(right),
    ])
    const { session_id } = await left.request('session.create', { cwd, expected_incarnation_id })
    assert.ok(session_id)
    const fence = { session_id, expected_incarnation_id }
    const initial = await left.request('session.list')
    assert.ok(initial.items.some(item => (item.session_id ?? item.sessionId) === session_id))
    const { watch_id } = await left.request('session.watch', { session_id, interests: [] })
    const [{ subscription_id: leftId }, { subscription_id: rightId }] = await Promise.all([
      left.request('approval.subscribe', { session_id }),
      right.request('approval.subscribe', { session_id }),
    ])

    await assert.rejects(left.request('session.send', {
      ...fence, expected_incarnation_id: 'stale-fixture-incarnation', content: 'Stale fixture.',
    }), { code: -32010 })
    const sent = await left.request('session.send', { ...fence, content: 'App Server approval fixture.' })
    assert.equal(sent.outcome, 'accepted')
    await left.notification('session.event', value =>
      value.watch_id === watch_id && value.event?.event?.type === 'turn/start')
    const [asked] = await Promise.all([
      left.notification('approval.changed', value => value.subscription_id === leftId && value.kind === 'asked'),
      right.notification('approval.changed', value => value.subscription_id === rightId && value.kind === 'asked'),
    ])

    const queued = await left.request('session.send', { ...fence, content: 'App Server queue fixture.' })
    assert.equal(queued.outcome, 'accepted')
    const queue = await left.request('queue.read', { session_id })
    assert.equal(queue.items.length, 1)
    const updated = await left.request('queue.update', {
      ...fence, item_id: queue.items[0].id, op: 'remove', expected_version: queue.version,
    })
    assert.equal(updated.outcome, 'accepted')
    assert.deepEqual(updated.items, [])
    assert.notEqual(updated.version, queue.version)

    const { approval_id, guard, version } = asked.approval
    const approval = { approval_id, guard, version, expected_incarnation_id, decision: 'approve' }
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
      const result = await client.request('session.create', {
        preferred_session_id: preferredSessionId,
        expected_incarnation_id: identities[index].incarnation_id,
      })
      return result.session_id
    }))
    const { state } = await clients[0].request('session.state', { session_id: preferredSessionId })
    assert.equal(state.running, false)
    const [{ profile_id, incarnation_id }] = identities
    return { profile_id, incarnation_id, session_ids: sessionIds }
  } finally {
    for (const client of clients) client.close()
  }
}

async function readAttachment(client, { session_id, attachment_ref, chunk_bytes = 7 }) {
  const { handle, size, media_type } = await client.request('attachment.open', { session_id, attachment_ref })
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

async function sourceTurns(client, { session_id, turns, label }) {
  assert.ok(Number.isInteger(turns) && turns > 0 && turns <= 520)
  for (let turn = 0; turn < turns; turn++) {
    const receipt = await client.request('session.send', {
      session_id, request_id: `fixture-${label}-${turn}`, content: `${label} ${turn}`,
    })
    assert.equal(receipt.outcome, 'accepted')
    const settled = await client.request('session.wait', { session_id, timeout_ms: 9_000, limit: 1 })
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
  for (; count < pages; count++) {
    const params = { session_id, limit, through_seq: head, cursor }
    const page = await client.request('session.history', params)
    head ??= page.head_seq
    assert.equal(page.head_seq, head)
    const events = page.events
    if (events.length) {
      assert.ok(events.every((event, index) => index === 0 || event.seq === events[index - 1].seq + 1))
      assert.ok(oldest === null || events.at(-1).seq === oldest - 1)
      newest ??= events.at(-1).seq
      oldest = events[0].seq
      records += events.length
    }
    // The native limit counts surface messages. A page can also include
    // intervening control events, so bound staging by encoded frame size.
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

async function watchAssistantFacts(client, { session_id, ready }) {
  const { watch_id } = await client.request('session.watch', { session_id })
  await client.notification('session.event', value =>
    value.watch_id === watch_id && value.event?.type === 'snapshot')
  await writeFile(ready, '', { flag: 'wx', mode: 0o600 })
  const frame = await client.notification('session.event', value =>
    value.watch_id === watch_id && value.event?.event?.type === 'assistant/message')
  const message = frame.event.event.data.message
  const text = message.content.filter(part => part.type === 'text').map(part => part.text).join('')
  return { bytes: Buffer.byteLength(text), sha256: createHash('sha256').update(text).digest('hex') }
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
      const { pid, dsh_version, server_version } = identity
      return { pid, dsh_version, server_version }
    }
    if (method === 'fixture.watch-assistant-facts') return await watchAssistantFacts(client, params)
    if (method === 'fixture.source-turns') return await sourceTurns(client, params)
    if (method === 'fixture.history-facts') return await historyFacts(client, params)
    if (method === 'fixture.cancel-history') return await cancelHistory(client, params)
    if (method === 'fixture.read-attachment') return await readAttachment(client, params)
    if (method === 'fixture.cancel-wait') {
      const foreign = await connectAppServer(endpoint)
      const { await_output: output, ...wait } = params
      const target = { ...wait, expected_incarnation_id: identity.incarnation_id }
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
    return await client.request(method, { ...params, expected_incarnation_id: identity.incarnation_id })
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
