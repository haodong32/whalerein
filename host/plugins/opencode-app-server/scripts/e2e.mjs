/**
 * Offline end-to-end verification against a real OpenCode 1.19.6 server.
 *
 * The harness starts the pinned `opencode serve` binary in a throwaway
 * HOME/XDG tree with a local OpenAI-compatible stub provider, installs the
 * built plugin as `<config>/opencode/plugins/whalerein-opencode-app-server.js`
 * (OpenCode 1.19.6 discovers `.ts`/`.js` files only; the built artifact keeps
 * its `.mjs` name), then drives the plugin's Unix-socket JSON-RPC surface.
 *
 * Covered scenarios:
 *  - initialize handshake identity/version/projection/features,
 *  - session listing and normalized history,
 *  - a text turn: live deltas -> committed history -> live.ended -> run_phase,
 *  - `client_request_id` replay,
 *  - a tool turn with a remote approval approve and `ToolActivity` in history,
 *  - a tool turn with a remote approval reject and a failed `ToolActivity`,
 *  - `model.list` with the configured project model,
 *  - a second directory instance (second workspace) with a distinct profile and
 *    concurrent turns (multi-window).
 *
 * Usage: `node scripts/e2e.mjs` with `OPENCODE_BIN` set or `opencode` on PATH.
 * No network is used: the stub provider is local and model fetching is disabled.
 */

import { spawn, spawnSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { connect } from 'node:net'
import http from 'node:http'
import {
  copyFile, mkdir, mkdtemp, readFile, readdir, realpath, rm, stat, writeFile,
} from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

if (process.platform === 'win32') {
  process.stdout.write('SKIP: the OpenCode app server is unsupported on Windows\n')
  process.exit(0)
}

const PACKAGE_ROOT = dirname(dirname(fileURLToPath(import.meta.url)))
const EXPECTED_OPENCODE_VERSION = '1.19.6'
const STUB_TEXT = 'Hello from the e2e stub.'
const INSTALL_FILE = 'whalerein-opencode-app-server.js'
const PACKAGE_FILE = 'whalerein-opencode-app-server.mjs'
const KEEP = process.env.E2E_KEEP_TMP === '1'
const TIMEOUT_MS = 120_000

const passed = []
let cleanup = []
let rpcClients = []
let serve
let stub
const serveLog = []

function pass(label) {
  passed.push(label)
  process.stdout.write(`PASS ${label}\n`)
}

function fail(message) {
  throw new Error(message)
}

function expect(condition, message) {
  if (!condition) fail(message)
}

function expectEqual(actual, expected, message) {
  if (actual !== expected) fail(`${message}: expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`)
}

function expectDeep(actual, expected, message) {
  const left = JSON.stringify(actual)
  const right = JSON.stringify(expected)
  if (left !== right) fail(`${message}: expected ${right}, got ${left}`)
}

function expectIncludes(items, value, message) {
  if (!Array.isArray(items) || !items.includes(value)) fail(`${message}: missing ${value}`)
}

function sha256(value) {
  return createHash('sha256').update(value).digest('hex')
}

async function waitFor(fn, timeoutMs, label) {
  const deadline = Date.now() + timeoutMs
  for (;;) {
    const value = await fn()
    if (value) return value
    if (Date.now() > deadline) fail(`timeout waiting for ${label}`)
    await new Promise(resolve => setTimeout(resolve, 25))
  }
}

function freePort() {
  const server = http.createServer()
  return new Promise((resolve, reject) => {
    server.once('error', reject)
    server.listen(0, '127.0.0.1', () => {
      const port = server.address().port
      server.close(() => resolve(port))
    })
  })
}

async function fetchJson(url, options = {}) {
  const response = await fetch(url, {
    headers: { 'content-type': 'application/json' },
    signal: AbortSignal.timeout(15_000),
    ...options,
  })
  const text = await response.text()
  if (!response.ok) fail(`${url} -> ${response.status} ${text}`)
  return text.length > 0 ? JSON.parse(text) : {}
}

// --- stub provider ----------------------------------------------------------

function startStub(modeFile) {
  const server = http.createServer((request, response) => {
    let body = ''
    request.on('data', chunk => { body += chunk })
    request.on('end', async () => {
      try {
        if (request.url === '/v1/models') {
          response.writeHead(200, { 'content-type': 'application/json' })
          response.end(JSON.stringify({ data: [{ id: 'fake-model', object: 'model' }] }))
          return
        }
        if (!request.url.startsWith('/v1/chat/completions')) {
          response.writeHead(404)
          response.end('not found')
          return
        }
        const payload = JSON.parse(body || '{}')
        const mode = (await readFile(modeFile, 'utf8')).trim()
        const messages = payload.messages ?? []
        // A tool result only suppresses the tool call inside the *same* turn:
        // later turns replay the whole conversation, including older tool rows.
        const lastUserIndex = messages.findLastIndex(message => message.role === 'user')
        const hasToolResult = messages.slice(lastUserIndex + 1).some(message => message.role === 'tool')
        const toolOffered = Array.isArray(payload.tools) && payload.tools.length > 0
        const wantsTool = mode === 'tool' && toolOffered && !hasToolResult
        response.writeHead(200, { 'content-type': 'text/event-stream', 'cache-control': 'no-cache', connection: 'keep-alive' })
        const chunk = extra => JSON.stringify({
          id: 'chatcmpl-e2e',
          object: 'chat.completion.chunk',
          created: Math.floor(Date.now() / 1000),
          model: 'fake-model',
          ...extra,
        })
        if (wantsTool) {
          response.write(`data: ${chunk({ choices: [{ index: 0, delta: { role: 'assistant', tool_calls: [{ index: 0, id: 'call_e2e', type: 'function', function: { name: 'bash', arguments: '' } }] }, finish_reason: null }] })}\n\n`)
          response.write(`data: ${chunk({ choices: [{ index: 0, delta: { tool_calls: [{ index: 0, function: { arguments: JSON.stringify({ command: 'echo e2e-tool-output', description: 'e2e permission fixture' }) } }] }, finish_reason: null }] })}\n\n`)
          response.write(`data: ${chunk({ choices: [{ index: 0, delta: {}, finish_reason: 'tool_calls' }], usage: { prompt_tokens: 10, completion_tokens: 5, total_tokens: 15 } })}\n\ndata: [DONE]\n\n`)
          response.end()
          return
        }
        // Title generation and plain turns both use the text response.
        response.write(`data: ${chunk({ choices: [{ index: 0, delta: { role: 'assistant', content: '' }, finish_reason: null }] })}\n\n`)
        for (const word of STUB_TEXT.split(/(?<=\s)/)) {
          response.write(`data: ${chunk({ choices: [{ index: 0, delta: { content: word }, finish_reason: null }] })}\n\n`)
        }
        response.write(`data: ${chunk({ choices: [{ index: 0, delta: {}, finish_reason: 'stop' }], usage: { prompt_tokens: 10, completion_tokens: 6, total_tokens: 16 } })}\n\ndata: [DONE]\n\n`)
        response.end()
      } catch (error) {
        response.writeHead(500)
        response.end(String(error))
      }
    })
  })
  return new Promise(resolve => {
    server.listen(0, '127.0.0.1', () => resolve({ server, port: server.address().port }))
  })
}

// --- minimal JSON-RPC client over the plugin unix socket --------------------

function connectRpc(socketPath) {
  return new Promise((resolve, reject) => {
    const socket = connect(socketPath)
    const notifications = []
    const pending = new Map()
    const waiters = new Set()
    let buffer = ''
    let nextId = 1
    socket.setEncoding('utf8')
    socket.on('error', reject)
    socket.on('data', chunk => {
      buffer += chunk
      for (;;) {
        const newline = buffer.indexOf('\n')
        if (newline === -1) break
        const line = buffer.slice(0, newline)
        buffer = buffer.slice(newline + 1)
        if (line.length === 0) continue
        const message = JSON.parse(line)
        if (message.id !== undefined) {
          const entry = pending.get(message.id)
          if (!entry) continue
          pending.delete(message.id)
          if (message.error) {
            entry.reject(Object.assign(new Error(message.error.message), { code: message.error.code, data: message.error.data }))
          } else {
            entry.resolve(message.result)
          }
          continue
        }
        notifications.push(message)
        for (const waiter of [...waiters]) {
          if (!waiter.predicate(message, notifications.length - 1)) continue
          waiters.delete(waiter)
          waiter.resolve(message)
        }
      }
    })
    socket.once('connect', () => {
      resolve({
        notifications,
        request(method, params = {}) {
          const id = nextId++
          return new Promise((resolveRequest, rejectRequest) => {
            pending.set(id, { resolve: resolveRequest, reject: rejectRequest })
            socket.write(`${JSON.stringify({ jsonrpc: '2.0', id, method, params })}\n`)
          })
        },
        count(method) {
          return notifications.filter(entry => entry.method === method).length
        },
        frames(method) {
          return notifications.filter(entry => entry.method === method)
        },
        waitFor(predicate, timeoutMs, label, fromIndex = 0) {
          const found = notifications.findIndex((entry, index) => index >= fromIndex && predicate(entry, index))
          if (found !== -1) return Promise.resolve(notifications[found])
          return new Promise((resolveWait, rejectWait) => {
            const waiter = { predicate, resolve: resolveWait }
            waiters.add(waiter)
            setTimeout(() => {
              if (!waiters.delete(waiter)) return
              rejectWait(new Error(`timeout waiting for ${label}`))
            }, timeoutMs).unref()
          })
        },
        close() {
          socket.destroy()
        },
      })
    })
  })
}

function indexOfEndedAndPhase(notifications, from) {
  const ended = notifications.findIndex((entry, index) => index >= from && entry.method === 'live.ended')
  if (ended === -1) return null
  const phase = notifications.findIndex((entry, index) => index > ended && entry.method === 'run_phase' && entry.params.running === false)
  if (phase === -1) return null
  return { ended, phase }
}

async function waitTurnEnd(rpc, from, label) {
  const result = await waitFor(() => indexOfEndedAndPhase(rpc.notifications, from), TIMEOUT_MS, label)
  return {
    endedIndex: result.ended,
    phaseIndex: result.phase,
    ended: rpc.notifications[result.ended],
    phase: rpc.notifications[result.phase],
  }
}

// --- main -------------------------------------------------------------------

async function main() {
  const opencodeBin = process.env.OPENCODE_BIN || 'opencode'
  const versionResult = spawnSync(opencodeBin, ['--version'], { encoding: 'utf8' })
  if (versionResult.error || versionResult.status !== 0) {
    fail(`cannot run OpenCode binary (${opencodeBin}); set OPENCODE_BIN`)
  }
  const opencodeVersion = versionResult.stdout.trim()
  expectEqual(opencodeVersion, EXPECTED_OPENCODE_VERSION, 'OpenCode binary version')
  pass(`opencode binary ${opencodeBin} version ${opencodeVersion}`)

  const root = await realpath(await mkdtemp(join(tmpdir(), 'whalerein-oc-e2e-')))
  const home = join(root, 'home')
  const configHome = join(home, '.config')
  const configDir = join(configHome, 'opencode')
  // The runtime directory must stay short: a macOS Unix socket path is limited
  // to 104 bytes and the throwaway HOME tree is long. `/tmp` keeps the socket
  // path well under the limit.
  const runDir = await mkdtemp(join(tmpdir(), 'wr-oc-run-'))
  const projectOne = join(root, 'project-one')
  const projectTwo = join(root, 'project-two')
  const modeFile = join(root, 'stub-mode')
  if (!KEEP) cleanup.push(() => rm(root, { recursive: true, force: true }))

  // Build and install the plugin as OpenCode discovers it.
  buildPlugin()
  const artifact = join(PACKAGE_ROOT, 'dist', PACKAGE_FILE)
  const artifactSource = await readFile(artifact, 'utf8')
  const metadata = artifactSource.split('\n')[0]
  const manifest = JSON.parse(await readFile(join(PACKAGE_ROOT, 'package.json'), 'utf8'))
  expectEqual(
    metadata,
    `// whalerein-plugin version=${manifest.version} protocol=1 projection=whalerein/app-server/v1 product=opencode`,
    'bundle metadata line',
  )
  await mkdir(join(configDir, 'plugins'), { recursive: true })
  const installed = join(configDir, 'plugins', INSTALL_FILE)
  await copyFile(artifact, installed)
  expect((await stat(installed)).isFile(), 'installed plugin file exists')
  pass(`plugin bundle built and installed as plugins/${INSTALL_FILE}`)

  // Throwaway HOME/XDG + project configs with a local fake provider.
  for (const project of [projectOne, projectTwo]) {
    await mkdir(join(project, '.opencode'), { recursive: true })
  }
  cleanup.push(() => rm(runDir, { recursive: true, force: true }))
  await writeFile(modeFile, 'text')

  stub = await startStub(modeFile)
  cleanup.unshift(() => new Promise(resolve => stub.server.close(resolve)))
  const projectConfig = JSON.stringify({
    model: 'fake/fake-model',
    small_model: 'fake/fake-model',
    permission: { bash: 'ask' },
    provider: {
      fake: {
        name: 'Fake',
        npm: '@ai-sdk/openai-compatible',
        options: { baseURL: `http://127.0.0.1:${stub.port}/v1`, apiKey: 'sk-e2e' },
        models: {
          'fake-model': {
            name: 'Fake Model',
            tool_call: true,
            attachment: false,
            reasoning: false,
            temperature: true,
            cost: { input: 0, output: 0 },
            limit: { context: 100000, output: 10000 },
          },
        },
      },
    },
  }, null, 2)
  await writeFile(join(projectOne, '.opencode', 'opencode.json'), projectConfig)
  await writeFile(join(projectTwo, '.opencode', 'opencode.json'), projectConfig)
  pass(`stub provider on 127.0.0.1:${stub.port}; isolated HOME at ${home}`)

  const port = await freePort()
  serve = spawn(opencodeBin, ['serve', '--port', String(port), '--hostname', '127.0.0.1'], {
    cwd: projectOne,
    env: {
      ...process.env,
      HOME: home,
      XDG_CONFIG_HOME: configHome,
      XDG_DATA_HOME: join(home, '.local', 'share'),
      XDG_CACHE_HOME: join(home, '.cache'),
      XDG_STATE_HOME: join(home, '.local', 'state'),
      OPENCODE_DISABLE_MODELS_FETCH: '1',
      WHALEREIN_APP_SERVER_RUN_DIR: runDir,
    },
    stdio: ['ignore', 'pipe', 'pipe'],
  })
  serve.stdout.on('data', data => serveLog.push(String(data)))
  serve.stderr.on('data', data => serveLog.push(String(data)))
  cleanup.unshift(async () => {
    if (serve && serve.exitCode === null) {
      serve.kill('SIGTERM')
      await Promise.race([
        new Promise(resolve => serve.once('exit', resolve)),
        new Promise(resolve => setTimeout(resolve, 5000)),
      ])
    }
  })
  await waitFor(async () => {
    try {
      const response = await fetch(`http://127.0.0.1:${port}/global/health`, { signal: AbortSignal.timeout(2000) })
      return response.ok
    } catch {
      return false
    }
  }, 45_000, 'opencode serve health')
  pass(`opencode serve listening on 127.0.0.1:${port}`)

  const directoryOne = await realpath(projectOne)
  const directoryTwo = await realpath(projectTwo)
  const health = await fetchJson(`http://127.0.0.1:${port}/global/health`)
  expectEqual(health.version, EXPECTED_OPENCODE_VERSION, 'serve health version')

  const sessionOne = await fetchJson(
    `http://127.0.0.1:${port}/session?directory=${encodeURIComponent(directoryOne)}`,
    { method: 'POST', body: '{}' },
  )
  const socketOne = await waitForSocket(runDir, directoryOne)
  const rpcOne = await connectRpc(socketOne)
  rpcClients.push(rpcOne)

  // initialize: identity, projection, version, capabilities and features.
  const hello = await rpcOne.request('initialize', {
    protocol_version: 1,
    client: { name: 'whalerein-e2e', version: '1.0.0' },
  })
  expectEqual(hello.protocol_version, 1, 'handshake protocol_version')
  expectEqual(hello.product, 'opencode', 'handshake product')
  expectEqual(hello.display_name, 'OpenCode', 'handshake display_name')
  expectEqual(hello.projection, 'whalerein/app-server/v1', 'handshake projection')
  expectEqual(hello.server_version, manifest.version, 'handshake server_version')
  expectEqual(hello.product_version, EXPECTED_OPENCODE_VERSION, 'handshake product_version')
  expectEqual(hello.profile, 'project-one', 'handshake profile')
  expectEqual(hello.profile_dir, directoryOne, 'handshake profile_dir')
  expectEqual(hello.home_dir, await realpath(configDir), 'handshake home_dir')
  expectEqual(hello.profile_id, sha256(`opencode\0${directoryOne}`), 'handshake profile_id derivation')
  expect(/^[a-f0-9]{32}$/.test(hello.incarnation_id), 'handshake incarnation_id shape')
  for (const method of [
    'session.list', 'session.state', 'session.wait_state', 'session.history', 'session.watch',
    'session.unwatch', 'session.watch_activity', 'session.unwatch_activity', 'session.create',
    'session.send', 'session.cancel', 'session.fork', 'session.message_reply', 'model.list',
    'model.read', 'model.select', 'approval.list', 'approval.subscribe', 'approval.unsubscribe',
    'approval.decide', 'rpc.bulk',
  ]) expectIncludes(hello.capabilities, method, 'handshake capability')
  expectDeep(hello.features, {
    live_text: true, live_reasoning: true, tool_activity: true, conversation_notices: true, attachments: false,
  }, 'handshake features')
  pass('initialize: identity, projection, version and capabilities')

  const listed = await rpcOne.request('session.list', {})
  expectEqual(listed.complete, true, 'session.list complete')
  const summary = listed.items.find(item => item.session_id === sessionOne.id)
  expect(summary, 'session.list contains the created session')
  expectEqual(summary.cwd, directoryOne, 'session.list cwd')
  expectEqual(summary.running, false, 'session.list running')
  pass(`session.list returns the session (${listed.items.length} row)`)

  const modelList = await rpcOne.request('model.list', {})
  expectDeep(modelList.default_selection, { provider: 'fake', model: 'fake-model' }, 'model.list configured default')
  expectEqual(modelList.complete, true, 'model.list complete')
  expectEqual(modelList.effect_scope, 'next_message', 'model.list effect_scope')
  const fakeGroup = modelList.groups.find(group => group.id === 'fake')
  expect(fakeGroup && fakeGroup.models.some(model => model.id === 'fake-model'), 'model.list contains fake/fake-model')
  pass('model.list uses the configured project model')

  const modelRead = await rpcOne.request('model.read', { session_id: sessionOne.id })
  expectEqual(modelRead.last_used, null, 'model.read last_used on a fresh session')
  expectDeep(modelRead.default_selection, { provider: 'fake', model: 'fake-model' }, 'model.read default selection')
  pass('model.read reports the catalog default')

  const watch = await rpcOne.request('session.watch', { session_id: sessionOne.id })
  expectEqual(watch.baseline_seq, 0, 'watch baseline')
  expect(typeof watch.watch_id === 'string', 'watch id')
  await rpcOne.waitFor(entry => entry.method === 'history.batch' && entry.params.watch_id === watch.watch_id, 10_000, 'opening history.batch')
  pass('session.watch opens with an empty baseline batch')

  // --- text turn: live streaming -> committed history -> turn boundary ----
  let mark = rpcOne.notifications.length
  const textSend = await rpcOne.request('session.send', {
    session_id: sessionOne.id,
    content: 'TEXT_TURN',
    request_id: 'msg_e2e_text_1',
    client_request_id: 'e2e-dedupe-text-1',
    expected_incarnation_id: hello.incarnation_id,
  })
  expectDeep(textSend, { outcome: 'accepted', message_id: 'msg_e2e_text_1' }, 'text session.send accepted')
  const textEnd = await waitTurnEnd(rpcOne, mark, 'text turn live.ended')
  const textFrames = rpcOne.notifications.slice(mark)
  const startedIndex = textFrames.findIndex(entry => entry.method === 'live.started')
  const runningIndex = textFrames.findIndex(entry => entry.method === 'run_phase' && entry.params.running === true)
  expect(runningIndex !== -1, 'text turn run_phase:true emitted')
  expect(startedIndex !== -1, 'text turn live.started emitted')
  expect(runningIndex < startedIndex, 'run_phase:true precedes live.started')
  expectEqual(textEnd.ended.params.committed, true, 'text turn live.ended committed')
  expectEqual(textEnd.ended.params.attempt, textFrames.find(entry => entry.method === 'live.started').params.attempt, 'live.ended attempt id')
  expect(Number.isSafeInteger(textEnd.ended.params.committed_seq), 'live.ended committed_seq')
  expectEqual(textEnd.phase.params.running, false, 'run_phase:false after live.ended')
  expectEqual(textEnd.phaseIndex, textEnd.endedIndex + 1, 'live.ended immediately precedes run_phase:false')
  const textDeltas = textFrames.filter(entry => entry.method === 'live.delta' && entry.params.kind === 'text')
  expect(textDeltas.length > 0, 'text live.delta frames emitted')
  expectEqual(textDeltas.map(entry => entry.params.text).join(''), STUB_TEXT, 'accumulated live text')
  const userBatch = textFrames.find(entry => entry.method === 'history.batch'
    && entry.params.messages.some(message => message.role === 'user'))
  expect(userBatch, 'user commit history.batch emitted')
  expectEqual(userBatch.params.messages[0].message_id, 'msg_e2e_text_1', 'user commit message id')
  const textBatch = textFrames.find(entry => entry.method === 'history.batch'
    && entry.params.messages.some(message => message.role === 'assistant'))
  expect(textBatch, 'assistant history.batch emitted')
  expect(textEnd.endedIndex > mark + textFrames.indexOf(textBatch), 'history.batch precedes live.ended')
  const batchMessage = textBatch.params.messages.find(message => message.role === 'assistant')
  expectEqual(batchMessage.blocks[0].type, 'text', 'history.batch text block')
  expectEqual(batchMessage.blocks[0].text, STUB_TEXT, 'history.batch committed text')
  pass('text turn: live.started/delta -> history.batch -> live.ended -> run_phase:false')

  const historyOne = await rpcOne.request('session.history', { session_id: sessionOne.id })
  expectEqual(historyOne.projection_id, 'whalerein/app-server/v1', 'history projection')
  expectEqual(historyOne.head_seq, 2, 'history head_seq')
  expectEqual(historyOne.messages.length, 2, 'history message count')
  expectEqual(historyOne.messages[0].message_id, 'msg_e2e_text_1', 'user message id is the send request id')
  expectEqual(historyOne.messages[0].delivery_id, 'msg_e2e_text_1', 'user delivery id')
  expectEqual(historyOne.messages[1].role, 'assistant', 'assistant message role')
  expectEqual(historyOne.messages[1].origin_attempt, historyOne.messages[1].message_id, 'assistant origin_attempt')
  expectEqual(historyOne.messages[1].text, STUB_TEXT, 'committed assistant text')
  const assistantId = historyOne.messages[1].message_id
  pass('session.history normalized: user delivery id and assistant attempt')

  const reply = await rpcOne.request('session.message_reply', {
    session_id: sessionOne.id,
    submitted_message_id: 'msg_e2e_text_1',
  })
  expectDeep(reply, {
    state: 'committed',
    message_id: assistantId,
    source_locator: `oc:msg:${assistantId}`,
    projection_id: 'whalerein/opencode/v1',
  }, 'message_reply committed evidence')
  pass('session.message_reply committed evidence projection')

  const replay = await rpcOne.request('session.send', {
    session_id: sessionOne.id,
    content: 'TEXT_TURN',
    request_id: 'msg_e2e_text_1',
    client_request_id: 'e2e-dedupe-text-1',
    expected_incarnation_id: hello.incarnation_id,
  })
  expectEqual(replay.replayed, true, 'session.send replay flag')
  expectEqual(replay.message_id, 'msg_e2e_text_1', 'session.send replay message id')
  await new Promise(resolve => setTimeout(resolve, 750))
  expectEqual(rpcOne.count('live.ended'), 1, 'replayed send produced no second turn')
  pass('session.send client_request_id replay (no second turn)')

  // --- tool turn: approval approve -> ToolActivity in history -------------
  const approvalSubscription = await rpcOne.request('approval.subscribe', { session_id: sessionOne.id })
  expect(typeof approvalSubscription.subscription_id === 'string', 'approval subscription id')
  await writeFile(modeFile, 'tool')
  mark = rpcOne.notifications.length
  const toolSend = await rpcOne.request('session.send', {
    session_id: sessionOne.id,
    content: 'TOOL_TURN_APPROVE',
    request_id: 'msg_e2e_tool_1',
    client_request_id: 'e2e-dedupe-tool-1',
    expected_incarnation_id: hello.incarnation_id,
  })
  expectEqual(toolSend.outcome, 'accepted', 'tool session.send accepted')
  const asked = await rpcOne.waitFor(
    entry => entry.method === 'approval.changed' && entry.params.kind === 'asked' && entry.params.approval.session_id === sessionOne.id,
    TIMEOUT_MS,
    'approval.changed asked',
  )
  const approval = asked.params.approval
  expectEqual(approval.approval_id.startsWith('per_'), true, 'approval id is the native permission id')
  expectEqual(approval.tool_name, 'bash', 'approval tool_name')
  expect(typeof approval.call_id === 'string' && approval.call_id.length > 0, 'approval call_id')
  expect(typeof approval.reason === 'string' && approval.reason.length > 0, 'approval reason')
  expect(/^[a-f0-9]{32}$/.test(approval.guard), 'approval guard shape')
  expectEqual(approval.version, 1, 'approval version')
  expect(approval.expires_at_unix_ms > approval.created_at_unix_ms, 'approval expiry after creation')
  pass('approval.changed asked with display-safe approval')

  const decided = await rpcOne.request('approval.decide', {
    approval_id: approval.approval_id,
    guard: approval.guard,
    version: approval.version,
    decision: 'approve',
    expected_incarnation_id: hello.incarnation_id,
  })
  expectEqual(decided.outcome, 'confirmed', 'approval.decide confirmed')
  expectEqual(decided.winner, 'remote', 'approval.decide winner remote')
  expectEqual(decided.decision, 'approve', 'approval.decide decision approve')
  expect(Number.isSafeInteger(decided.settled_at_unix_ms), 'approval.decide settled_at')
  const duplicateDecision = await rpcOne.request('approval.decide', {
    approval_id: approval.approval_id,
    guard: approval.guard,
    version: approval.version,
    decision: 'reject',
    expected_incarnation_id: hello.incarnation_id,
  })
  expectEqual(duplicateDecision.outcome, 'already_resolved', 'second approval.decide already_resolved')
  const approvedNotice = await rpcOne.waitFor(
    entry => entry.method === 'approval.changed' && entry.params.kind === 'resolved' && entry.params.winner === 'remote',
    TIMEOUT_MS,
    'approval.changed resolved',
  )
  expectEqual(approvedNotice.params.decision, 'approve', 'approval resolved decision')
  const toolEnd = await waitTurnEnd(rpcOne, mark, 'tool turn end')
  expectEqual(toolEnd.ended.params.committed, true, 'tool turn committed')
  const toolHistory = await rpcOne.request('session.history', { session_id: sessionOne.id })
  const toolMessages = toolHistory.messages.filter(message => message.role === 'assistant')
  const toolBlock = toolMessages
    .flatMap(message => message.blocks ?? [])
    .find(block => block.type === 'tool_activity' && block.name === 'bash')
  expect(toolBlock, 'approved tool activity in history')
  expectEqual(toolBlock.outcome, 'succeeded', 'approved tool outcome')
  expectEqual(toolBlock.failure_code, undefined, 'approved tool has no failure code')
  expect(toolBlock.result.some(part => part.type === 'text' && part.text.includes('e2e-tool-output')), 'approved tool result text')
  pass('tool turn: approval approve -> succeeded ToolActivity in history')

  // --- tool turn: approval reject -> failed ToolActivity -------------------
  await writeFile(modeFile, 'tool')
  mark = rpcOne.notifications.length
  await rpcOne.request('session.send', {
    session_id: sessionOne.id,
    content: 'TOOL_TURN_REJECT',
    request_id: 'msg_e2e_tool_2',
    client_request_id: 'e2e-dedupe-tool-2',
    expected_incarnation_id: hello.incarnation_id,
  })
  const rejectAsked = await rpcOne.waitFor(
    entry => entry.method === 'approval.changed' && entry.params.kind === 'asked' && entry.params.approval.session_id === sessionOne.id,
    TIMEOUT_MS,
    'reject approval asked',
    mark,
  ).catch(() => null)
  expect(rejectAsked, 'reject approval asked')
  const rejected = await rpcOne.request('approval.decide', {
    approval_id: rejectAsked.params.approval.approval_id,
    guard: rejectAsked.params.approval.guard,
    version: rejectAsked.params.approval.version,
    decision: 'reject',
    expected_incarnation_id: hello.incarnation_id,
  })
  expectEqual(rejected.outcome, 'confirmed', 'reject decision confirmed')
  expectEqual(rejected.decision, 'reject', 'reject decision value')
  await waitTurnEnd(rpcOne, mark, 'reject turn end')
  const rejectedHistory = await rpcOne.request('session.history', { session_id: sessionOne.id })
  const rejectedBlock = rejectedHistory.messages
    .flatMap(message => message.blocks ?? [])
    .find(block => block.type === 'tool_activity' && block.call_id === 'call_e2e' && block.outcome === 'failed')
  expect(rejectedBlock, 'rejected tool activity in history')
  expectEqual(rejectedBlock.failure_code, 'tool_error', 'rejected tool failure code')
  pass('tool turn: approval reject -> failed ToolActivity (tool_error)')

  // --- history paging ------------------------------------------------------
  const pageOne = await rpcOne.request('session.history', { session_id: sessionOne.id, limit: 2 })
  expect(pageOne.messages.length <= 2, 'history limit page size')
  expectEqual(pageOne.has_more, true, 'history page has_more')
  expect(pageOne.next_cursor, 'history older-page cursor')
  const pageTwo = await rpcOne.request('session.history', { session_id: sessionOne.id, cursor: pageOne.next_cursor, limit: 2 })
  expect(pageTwo.messages.length > 0, 'history second page')
  expect(pageTwo.messages[0].message_id !== pageOne.messages[0].message_id, 'history pages do not repeat')
  expectEqual(pageTwo.head_seq, pageOne.head_seq, 'history cut pinned across pages')
  const forward = await rpcOne.request('session.history', { session_id: sessionOne.id, after_seq: -1, limit: 2 })
  expectEqual(forward.messages.length, 2, 'history forward page size')
  expectEqual(forward.messages[0].message_id, historyOne.messages[0].message_id, 'history forward starts at the beginning')
  pass('session.history older-page and forward-repair paging')

  // --- second directory instance: distinct profile + concurrent turns ------
  const sessionTwo = await fetchJson(
    `http://127.0.0.1:${port}/session?directory=${encodeURIComponent(directoryTwo)}`,
    { method: 'POST', body: '{}' },
  )
  const socketTwo = await waitForSocket(runDir, directoryTwo)
  expect(socketTwo !== socketOne, 'second instance has its own socket')
  expectEqual((await readdir(runDir)).filter(name => name.endsWith('.sock')).length, 2, 'two live endpoints')
  const rpcTwo = await connectRpc(socketTwo)
  rpcClients.push(rpcTwo)
  const helloTwo = await rpcTwo.request('initialize', { protocol_version: 1, client: { name: 'whalerein-e2e', version: '1.0.0' } })
  expectEqual(helloTwo.profile, 'project-two', 'second instance profile')
  expectEqual(helloTwo.profile_dir, directoryTwo, 'second instance profile_dir')
  expectEqual(helloTwo.profile_id, sha256(`opencode\0${directoryTwo}`), 'second profile_id derivation')
  expect(helloTwo.profile_id !== hello.profile_id, 'distinct profile ids')
  expect(helloTwo.incarnation_id !== hello.incarnation_id, 'distinct incarnations')
  const listedTwo = await rpcTwo.request('session.list', {})
  expectEqual(listedTwo.items.some(item => item.session_id === sessionOne.id), false, 'second instance does not list the first session')
  expectEqual(listedTwo.items.some(item => item.session_id === sessionTwo.id), true, 'second instance lists its own session')
  pass('two directory instances: two sockets, distinct profiles/incarnations')

  const watchTwo = await rpcTwo.request('session.watch', { session_id: sessionTwo.id })
  await rpcTwo.waitFor(entry => entry.method === 'history.batch' && entry.params.watch_id === watchTwo.watch_id, 10_000, 'second instance opening batch')
  await writeFile(modeFile, 'text')
  const markOne = rpcOne.notifications.length
  const markTwo = rpcTwo.notifications.length
  await Promise.all([
    rpcOne.request('session.send', {
      session_id: sessionOne.id,
      content: 'CONCURRENT_ONE',
      request_id: 'msg_e2e_concurrent_1',
      expected_incarnation_id: hello.incarnation_id,
    }),
    rpcTwo.request('session.send', {
      session_id: sessionTwo.id,
      content: 'CONCURRENT_TWO',
      request_id: 'msg_e2e_concurrent_2',
      expected_incarnation_id: helloTwo.incarnation_id,
    }),
  ])
  const [endOne, endTwo] = await Promise.all([
    waitTurnEnd(rpcOne, markOne, 'concurrent turn one'),
    waitTurnEnd(rpcTwo, markTwo, 'concurrent turn two'),
  ])
  expectEqual(endOne.ended.params.committed, true, 'concurrent turn one committed')
  expectEqual(endTwo.ended.params.committed, true, 'concurrent turn two committed')
  const concurrentOne = await rpcOne.request('session.history', { session_id: sessionOne.id })
  const concurrentTwo = await rpcTwo.request('session.history', { session_id: sessionTwo.id })
  expect(concurrentOne.messages.some(message => message.message_id === 'msg_e2e_concurrent_1'), 'concurrent one committed to its instance')
  expect(concurrentTwo.messages.some(message => message.message_id === 'msg_e2e_concurrent_2'), 'concurrent two committed to its instance')
  expectEqual(concurrentTwo.messages.some(message => message.message_id === 'msg_e2e_concurrent_1'), false, 'instances stay isolated')
  pass('concurrent turns on two workspaces stay isolated (multi-window)')

  process.stdout.write(`\nPASS SUMMARY: ${passed.length} checks passed; OpenCode ${opencodeVersion} offline e2e complete\n`)
}

function buildPlugin() {
  const result = spawnSync(process.execPath, [join(PACKAGE_ROOT, 'scripts', 'build.mjs')], {
    cwd: PACKAGE_ROOT,
    encoding: 'utf8',
  })
  if (result.status !== 0) fail(`plugin build failed:\n${result.stderr}`)
}

async function waitForSocket(runDir, directory) {
  const profileHash8 = sha256(directory).slice(0, 8)
  const found = await waitFor(async () => {
    const entries = await readdir(runDir).catch(() => [])
    const match = entries.find(name => name.startsWith(profileHash8) && name.endsWith('.sock'))
    return match ? join(runDir, match) : null
  }, 45_000, `plugin socket for ${directory}`)
  return found
}

let exitCode = 0
try {
  await main()
} catch (error) {
  exitCode = 1
  process.stderr.write(`\nFAIL ${error?.stack ?? error}\n`)
  if (serveLog.length > 0) {
    process.stderr.write('--- opencode serve log (tail) ---\n')
    process.stderr.write(serveLog.join('').split('\n').slice(-40).join('\n') + '\n')
  }
  if (serve?.exitCode !== null && serve?.exitCode !== undefined) {
    process.stderr.write(`opencode serve exited with ${serve.exitCode}\n`)
  }
} finally {
  for (const rpc of rpcClients) {
    try { rpc.close() } catch { /* best effort */ }
  }
  for (const step of cleanup) {
    try { await step() } catch { /* best effort */ }
  }
  if (exitCode !== 0) {
    process.stderr.write('\nFAIL SUMMARY: offline OpenCode e2e failed\n')
  } else if (KEEP) {
    process.stdout.write('kept temporary directories\n')
  }
}
process.exit(exitCode)
