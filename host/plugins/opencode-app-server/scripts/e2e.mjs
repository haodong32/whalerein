/**
 * End-to-end verification against a real OpenCode v2 server.
 *
 * Starts the local `opencode` / `opencode-cli` binary in an isolated throwaway
 * HOME/XDG tree, installs the built plugin as
 * `<config>/opencode/plugins/whalerein-opencode-app-server.js`, boots two
 * workspace locations, and exercises the Unix-socket JSON-RPC surface.
 *
 * Usage: `node scripts/e2e.mjs` (uses `OPENCODE_BIN`, `opencode` on PATH, or
 * `/Applications/OpenCode.app/Contents/Resources/opencode-cli` on macOS).
 */

import { spawn, spawnSync } from 'node:child_process'
import { accessSync, constants as fsConstants } from 'node:fs'
import { copyFile, mkdir, mkdtemp, readdir, realpath, rm } from 'node:fs/promises'
import { connect } from 'node:net'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

if (process.platform === 'win32') {
  process.stdout.write('SKIP: the OpenCode app server is unsupported on Windows\n')
  process.exit(0)
}

const PACKAGE_ROOT = dirname(dirname(fileURLToPath(import.meta.url)))
const INSTALL_FILE = 'whalerein-opencode-app-server.js'
const PACKAGE_FILE = 'whalerein-opencode-app-server.mjs'
const KEEP = process.env.E2E_KEEP_TMP === '1'

const passed = []

function pass(label) {
  passed.push(label)
  process.stdout.write(`PASS ${label}\n`)
}

function expect(condition, message) {
  if (!condition) throw new Error(message)
}

function expectEqual(actual, expected, message) {
  if (actual !== expected) {
    throw new Error(`${message}: expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`)
  }
}

function resolveBinary() {
  if (process.env.OPENCODE_BIN) return process.env.OPENCODE_BIN
  const which = spawnSync('which', ['opencode'], { encoding: 'utf8' })
  if (which.status === 0 && which.stdout.trim()) return which.stdout.trim()
  if (process.platform === 'darwin') {
    const appCli = '/Applications/OpenCode.app/Contents/Resources/opencode-cli'
    try {
      accessSync(appCli, fsConstants.X_OK)
      return appCli
    } catch {
      // fall through
    }
  }
  throw new Error('Could not find opencode binary; set OPENCODE_BIN or install OpenCode v2')
}

async function waitFor(fn, timeoutMs, label) {
  const deadline = Date.now() + timeoutMs
  for (;;) {
    const value = await fn()
    if (value) return value
    if (Date.now() > deadline) throw new Error(`timeout waiting for ${label}`)
    await new Promise(resolve => setTimeout(resolve, 100))
  }
}

function connectRpc(sockPath) {
  return new Promise((resolve, reject) => {
    const socket = connect(sockPath)
    let buffer = ''
    let nextId = 1
    const pending = new Map()
    const notifications = []
    socket.on('error', reject)
    socket.on('connect', () => {
      resolve({
        notifications,
        call(method, params = {}) {
          const id = nextId++
          return new Promise((res, rej) => {
            pending.set(id, { res, rej })
            socket.write(`${JSON.stringify({ jsonrpc: '2.0', id, method, params })}\n`)
          })
        },
        close() { socket.destroy() },
      })
    })
    socket.on('data', chunk => {
      buffer += chunk.toString('utf8')
      let idx
      while ((idx = buffer.indexOf('\n')) !== -1) {
        const line = buffer.slice(0, idx)
        buffer = buffer.slice(idx + 1)
        if (!line.trim()) continue
        const msg = JSON.parse(line)
        if (msg.id !== undefined && pending.has(msg.id)) {
          const { res, rej } = pending.get(msg.id)
          pending.delete(msg.id)
          if (msg.error) rej(msg.error)
          else res(msg.result)
        } else if (msg.method) {
          notifications.push(msg)
        }
      }
    })
  })
}

async function main() {
  const bin = resolveBinary()
  const built = spawnSync(process.execPath, [join(PACKAGE_ROOT, 'scripts', 'build.mjs')], {
    cwd: PACKAGE_ROOT,
    encoding: 'utf8',
  })
  expect(built.status === 0, `build failed: ${built.stderr}`)
  pass('build deterministic bundle')

  const root = await realpath(await mkdtemp('/tmp/wr-oc-e2e-'))
  const cfg = join(root, '.config')
  const data = join(root, 'data')
  const state = join(root, 'state')
  const cache = join(root, 'cache')
  const runDir = join(root, 'run')
  const ws1 = join(root, 'workspace-one')
  const ws2 = join(root, 'workspace-two')
  await Promise.all([
    mkdir(join(cfg, 'opencode', 'plugins'), { recursive: true }),
    mkdir(data, { recursive: true }),
    mkdir(state, { recursive: true }),
    mkdir(cache, { recursive: true }),
    mkdir(runDir, { recursive: true, mode: 0o700 }),
    mkdir(ws1, { recursive: true }),
    mkdir(ws2, { recursive: true }),
  ])
  await copyFile(join(PACKAGE_ROOT, 'dist', PACKAGE_FILE), join(cfg, 'opencode', 'plugins', INSTALL_FILE))

  const serve = spawn(bin, ['serve', '--port', '0', '--print-logs', '--log-level', 'info'], {
    cwd: ws1,
    env: {
      ...process.env,
      HOME: root,
      XDG_CONFIG_HOME: cfg,
      XDG_DATA_HOME: data,
      XDG_STATE_HOME: state,
      XDG_CACHE_HOME: cache,
      WHALEREIN_APP_SERVER_RUN_DIR: runDir,
    },
    stdio: ['ignore', 'pipe', 'pipe'],
  })

  let url = null
  let password = null
  const onData = chunk => {
    for (const line of chunk.toString('utf8').split('\n')) {
      const m = /http:\/\/127\.0\.0\.1:\d+/.exec(line)
      if (m && !url) url = m[0]
      const pw = /server password (\S+)/.exec(line)
      if (pw && !password) password = pw[1]
    }
  }
  serve.stdout.on('data', onData)
  serve.stderr.on('data', onData)

  const clients = []
  try {
    await waitFor(() => url && password, 15_000, 'opencode serve startup')
    const auth = `Basic ${Buffer.from(`opencode:${password}`).toString('base64')}`

    // Boot workspace-one.
    const r1 = await fetch(`${url}/api/model`, {
      headers: { authorization: auth, 'x-opencode-directory': ws1 },
    })
    expectEqual(r1.status, 200, 'GET /api/model workspace-one')

    const sock1 = await waitFor(async () => {
      const entries = await readdir(runDir)
      const s = entries.find(e => e.endsWith('.sock'))
      return s ? join(runDir, s) : null
    }, 10_000, 'workspace-one socket')
    pass('workspace-one plugin loaded and socket discovered')

    const c1 = await connectRpc(sock1)
    clients.push(c1)

    const init1 = await c1.call('initialize', {
      protocol_version: 1,
      client: { name: 'e2e', version: '0.1.0' },
    })
    expectEqual(init1.product, 'opencode', 'product')
    expectEqual(init1.projection, 'whalerein/app-server/v1', 'projection')
    expectEqual(init1.profile, 'workspace-one', 'profile')
    expect(Number(init1.product_version.split('.')[0]) >= 2, `expected v2+, got ${init1.product_version}`)
    pass('initialize handshake')

    const ping = await c1.call('ping')
    expectEqual(ping.ok, true, 'ping.ok')
    pass('ping')

    const models = await c1.call('model.list')
    expect(models.groups.length > 0, 'model.list returned groups')
    expectEqual(models.effect_scope, 'session', 'model.list effect_scope')
    pass('model.list')

    const created = await c1.call('session.create', { expected_incarnation_id: init1.incarnation_id })
    expect(typeof created.session_id === 'string' && created.session_id.length > 0, 'session.create id')
    pass('session.create')

    const listed = await c1.call('session.list')
    expect(listed.items.some(item => item.session_id === created.session_id), 'session.list includes created')
    pass('session.list')

    const firstGroup = models.groups[0]
    const firstModel = firstGroup.models[0]
    const sel = await c1.call('model.select', {
      session_id: created.session_id,
      provider: firstGroup.id,
      model: firstModel.id,
      expected_incarnation_id: init1.incarnation_id,
    })
    expectEqual(sel.selected.model, firstModel.id, 'model.select model')
    const mread = await c1.call('model.read', { session_id: created.session_id })
    expectEqual(mread.next?.model, firstModel.id, 'model.read persisted selection')
    pass('model.select and model.read')

    const hist = await c1.call('session.history', { session_id: created.session_id })
    expectEqual(hist.head_seq, 0, 'internal model-switched plumbing filtered from history')
    expectEqual(hist.messages.length, 0, 'empty conversation history')
    pass('session.history filters internal v2 plumbing')

    const st = await c1.call('session.state', { session_id: created.session_id })
    expectEqual(st.state.running, false, 'session.state idle')
    const wst = await c1.call('session.wait_state', { session_id: created.session_id })
    expectEqual(wst.state.running, false, 'session.wait_state idle')
    pass('session.state and session.wait_state')

    const watch = await c1.call('session.watch', { session_id: created.session_id })
    await waitFor(() => c1.notifications.some(n => n.method === 'history.batch'), 2000, 'opening history.batch')
    await c1.call('session.unwatch', { watch_id: watch.watch_id })
    pass('session.watch and session.unwatch')

    let forkRejected = false
    try {
      await c1.call('session.fork', { session_id: created.session_id, expected_incarnation_id: init1.incarnation_id })
    } catch (err) {
      forkRejected = err?.message === 'unsupported_capability'
    }
    expect(forkRejected, 'session.fork must report unsupported_capability')
    pass('session.fork reports unsupported_capability')

    // Boot a second workspace location (multi-window isolation).
    const r2 = await fetch(`${url}/api/model`, {
      headers: { authorization: auth, 'x-opencode-directory': ws2 },
    })
    expectEqual(r2.status, 200, 'GET /api/model workspace-two')
    const sock2 = await waitFor(async () => {
      const entries = await readdir(runDir)
      const s = entries.find(e => e.endsWith('.sock') && join(runDir, e) !== sock1)
      return s ? join(runDir, s) : null
    }, 10_000, 'workspace-two socket')

    const c2 = await connectRpc(sock2)
    clients.push(c2)
    const init2 = await c2.call('initialize', {
      protocol_version: 1,
      client: { name: 'e2e', version: '0.1.0' },
    })
    expectEqual(init2.profile, 'workspace-two', 'second workspace profile')
    expect(init2.profile_id !== init1.profile_id, 'distinct profile_ids across workspaces')
    pass('multi-workspace distinct profile isolation')

    process.stdout.write(`ALL ${passed.length} E2E CHECKS PASSED\n`)
  } finally {
    for (const c of clients) c.close()
    serve.kill('SIGTERM')
    await new Promise(resolve => setTimeout(resolve, 300))
    if (!KEEP) await rm(root, { recursive: true, force: true }).catch(() => {})
  }
}

await main()
