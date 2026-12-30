import assert from 'node:assert/strict'
import { randomBytes } from 'node:crypto'
import { once } from 'node:events'
import { existsSync } from 'node:fs'
import { mkdir, mkdtemp, readFile, readdir, rm } from 'node:fs/promises'
import { createConnection } from 'node:net'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { createInterface } from 'node:readline'
import { test } from 'node:test'
import { fileURLToPath } from 'node:url'

import { defineProduct, startTransport } from '../index.js'

// The native helper is still packaged by the DSH plugin until the crate moves;
// the kit test uses the staged helper and skips explicitly when it is absent.
const PIPE_HELPER = fileURLToPath(new URL(
  `../../dsh-app-server/bin/win32-${process.arch}/dsh-app-server-pipe.exe`,
  import.meta.url,
))
const PRODUCT = defineProduct({
  product: 'test',
  displayName: 'Test',
  projection: 'whalerein/app-server/v1',
  serverVersion: '0.1.0',
  // Must match the helper's public-pipe base (the helper also uses it for the
  // authenticated internal relay pipes).
  pipeBase: '\\\\.\\pipe\\dsh-app-server-',
  pipeExecutable: PIPE_HELPER,
})

const WINDOWS = {
  skip: process.platform !== 'win32'
    ? 'Requires Windows named pipes'
    : !existsSync(PIPE_HELPER) ? 'Windows pipe helper is not staged in host/plugins/dsh-app-server/bin' : false,
  timeout: 20_000,
}

async function request(socket, lines, id, method, params = {}) {
  socket.write(JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n')
  const { value } = await lines.next()
  const reply = JSON.parse(value)
  assert.equal(reply.id, id)
  return reply
}

test('the transport serves independent clients over the packaged Windows pipe', WINDOWS, async t => {
  const base = await mkdtemp(join(tmpdir(), 'app-server-kit-windows-'))
  t.after(() => rm(base, { recursive: true, force: true }))
  const runtime = join(base, 'run')
  const identity = {
    profile: 'test',
    profile_id: 'b'.repeat(32),
    profile_dir: base,
    home_dir: base,
    incarnation_id: randomBytes(16).toString('hex'),
    started_at_unix_ms: Date.now(),
  }
  const server = await startTransport({
    product: PRODUCT,
    directory: runtime,
    identity,
    capabilities: ['session.list'],
    features: {},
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
      assert.equal(hello.result.product, 'test')
      assert.equal(hello.result.projection, 'whalerein/app-server/v1')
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
  const base = await mkdtemp(join(tmpdir(), 'app-server-kit-windows-'))
  t.after(() => rm(base, { recursive: true, force: true }))
  const directory = join(base, 'run')
  await mkdir(directory)
  await assert.rejects(startTransport({
    product: PRODUCT,
    directory,
    identity: {
      profile: 'test',
      profile_id: 'b'.repeat(32),
      profile_dir: base,
      home_dir: base,
      incarnation_id: randomBytes(16).toString('hex'),
    },
    methods: {},
    capabilities: [],
    features: {},
  }), /pipe component stopped/)
  assert.deepEqual(await readdir(directory), [])
})
