import assert from 'node:assert/strict'
import { randomBytes } from 'node:crypto'
import { once } from 'node:events'
import { mkdir, mkdtemp, readFile, readdir, rm } from 'node:fs/promises'
import { createConnection } from 'node:net'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { createInterface } from 'node:readline'
import { test } from 'node:test'
import { startTransport } from '../src/transport.js'

const WINDOWS = { skip: process.platform !== 'win32' ? 'Requires Windows named pipes' : false, timeout: 20_000 }

async function request(socket, lines, id, method, params = {}) {
  socket.write(JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n')
  const { value } = await lines.next()
  const reply = JSON.parse(value)
  assert.equal(reply.id, id)
  return reply
}

test('the standalone plugin serves independent clients over the packaged Windows pipe', WINDOWS, async t => {
  const base = await mkdtemp(join(tmpdir(), 'dsh-app-server-windows-'))
  t.after(() => rm(base, { recursive: true, force: true }))
  const runtime = join(base, 'run')
  const identity = {
    profile_dir: base,
    incarnation_id: randomBytes(16).toString('hex'),
    started_at_unix_ms: Date.now(),
  }
  const server = await startTransport({
    directory: runtime, identity, capabilities: ['session.list'], features: {},
    methods: { 'session.list': () => ({ items: [] }) },
  })
  try {
    const name = server.endpoint.slice('pipe://'.length)
    const [pointer] = await readdir(runtime)
    assert.equal(pointer, `${name}.pipe`)
    const pipe = await readFile(join(runtime, pointer), 'utf8')
    assert.equal(pipe, `\\\\.\\pipe\\dsh-app-server-${name}`)
    const clients = await Promise.all([0, 1].map(async () => {
      const socket = createConnection(pipe)
      socket.on('error', () => {})
      t.after(() => socket.destroy())
      await once(socket, 'connect')
      const lines = createInterface({ input: socket })[Symbol.asyncIterator]()
      const hello = await request(socket, lines, 1, 'initialize', {
        client: { name: 'fixture', version: '1' }, protocol_version: 1,
      })
      assert.equal(hello.result.incarnation_id, identity.incarnation_id)
      return { socket, lines }
    }))
    const closed = once(clients[0].socket, 'close')
    clients[0].socket.destroy()
    await closed
    assert.deepEqual((await request(clients[1].socket, clients[1].lines, 2, 'session.list')).result, { items: [] })
    assert.equal((await request(clients[1].socket, clients[1].lines, 3, 'ping')).result.ok, true)
  } finally {
    await server.close()
  }
  assert.deepEqual(await readdir(runtime), [])
})

test('Windows pipe startup rejects an ordinary inherited runtime directory', WINDOWS, async t => {
  const base = await mkdtemp(join(tmpdir(), 'dsh-app-server-windows-'))
  t.after(() => rm(base, { recursive: true, force: true }))
  const directory = join(base, 'run')
  await mkdir(directory)
  await assert.rejects(startTransport({
    directory, identity: { profile_dir: base, incarnation_id: randomBytes(16).toString('hex') },
    methods: {}, capabilities: [], features: {},
  }), /pipe component stopped/)
  assert.deepEqual(await readdir(directory), [])
})
