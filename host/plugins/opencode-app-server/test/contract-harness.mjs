/**
 * Real-plugin process harness for cross-process Rust ↔ JS App Server Protocol
 * v1 contract tests (`host/adapters/opencode/tests/contract.rs`).
 *
 * Boots the real `opencode-app-server` plugin attached to two workspaces in
 * one process, backed by an in-memory OpenCode v2 `ctx` that emits authentic
 * OpenCode v2 streaming, message, and permission lifecycle events.
 */

import { mkdir, realpath } from 'node:fs/promises'
import { join } from 'node:path'

import plugin from '../src/index.js'
import { assistantMessage, createFakeOpenCode, userMessage } from './fake-opencode.js'

const runDir = process.env.WR_CONTRACT_RUN_DIR
const configHome = process.env.WR_CONTRACT_CONFIG_HOME
const workspaceRoot = process.env.WR_CONTRACT_WORKSPACE_ROOT
if (!runDir || !configHome || !workspaceRoot) {
  throw new Error('WR_CONTRACT_RUN_DIR, WR_CONTRACT_CONFIG_HOME, and WR_CONTRACT_WORKSPACE_ROOT are required')
}

const wsAlpha = join(workspaceRoot, 'workspace-alpha')
const wsBeta = join(workspaceRoot, 'workspace-beta')
const configDir = join(configHome, 'opencode')
await mkdir(wsAlpha, { recursive: true })
await mkdir(wsBeta, { recursive: true })
await mkdir(configDir, { recursive: true })

const alphaDir = await realpath(wsAlpha)
const betaDir = await realpath(wsBeta)

const alpha = createFakeOpenCode({
  directory: alphaDir,
  configDir,
  sessions: [
    {
      id: 'ses_greeting',
      title: 'Greeting',
      time: { created: 1_700_000_000_000, updated: 1_700_000_000_500 },
    },
  ],
})
alpha.state.messages.set('ses_greeting', [
  userMessage('msg_u1', '你好', { time: { created: 1_700_000_000_001 } }),
  assistantMessage('msg_a1', {
    text: '你好！有什么我可以帮你的吗？',
    time: { created: 1_700_000_000_002, completed: 1_700_000_000_003 },
  }),
])

const beta = createFakeOpenCode({
  directory: betaDir,
  configDir,
  sessions: [
    {
      id: 'ses_beta',
      title: 'Beta Project',
      time: { created: 1_700_000_001_000, updated: 1_700_000_001_500 },
    },
  ],
})
beta.state.messages.set('ses_beta', [
  userMessage('msg_b1', 'status', { time: { created: 1_700_000_001_001 } }),
])

let eventSeq = 1
const nextEventId = () => `ev_${eventSeq++}`
let messageSeq = 10
const pendingApprovals = new Map()

// Override alpha.ctx.session.prompt and permission.reply so prompts drive
// realistic asynchronous OpenCode v2 event streams and tool approvals.
alpha.ctx.session.prompt = async (call) => {
  const sessionID = call?.sessionID
  const list = alpha.state.messages.get(sessionID) ?? []
  const userId = `msg_u${messageSeq++}`
  const assistantId = `msg_a${messageSeq++}`
  const now = 1_700_000_010_000 + messageSeq * 10
  const text = call?.text ?? ''
  list.push(userMessage(userId, text, { time: { created: now } }))
  alpha.state.messages.set(sessionID, list)

  const requiresApproval = text.includes('运行命令')
  setTimeout(() => {
    alpha.pushEvent({
      id: nextEventId(),
      type: 'session.execution.started',
      location: { directory: alphaDir },
      data: { sessionID },
    })
    alpha.pushEvent({
      id: nextEventId(),
      type: 'session.inbox.delivered',
      location: { directory: alphaDir },
      data: { sessionID, inboxID: userId },
    })

    if (!requiresApproval) {
      alpha.pushEvent({
        id: nextEventId(),
        type: 'session.text.delta',
        location: { directory: alphaDir },
        data: { sessionID, assistantMessageID: assistantId, ordinal: 0, delta: '已收到，' },
      })
      setTimeout(() => {
        alpha.pushEvent({
          id: nextEventId(),
          type: 'session.text.delta',
          location: { directory: alphaDir },
          data: { sessionID, assistantMessageID: assistantId, ordinal: 0, delta: '一切正常。' },
        })
        list.push(assistantMessage(assistantId, {
          text: '已收到，一切正常。',
          time: { created: now + 20, completed: now + 40 },
        }))
        alpha.pushEvent({
          id: nextEventId(),
          type: 'session.step.ended',
          location: { directory: alphaDir },
          data: { sessionID, assistantMessageID: assistantId },
        })
        alpha.pushEvent({
          id: nextEventId(),
          type: 'session.execution.succeeded',
          location: { directory: alphaDir },
          data: { sessionID },
        })
      }, 25)
      return
    }

    const permission = {
      id: 'perm_cmd_1',
      sessionID,
      action: 'bash',
      resources: ['ls -la'],
      save: ['ls -la'],
      metadata: { command: 'ls -la' },
      source: { type: 'tool', id: 'call_bash_1', messageID: assistantId },
    }
    alpha.state.permissions.set(sessionID, [permission])
    pendingApprovals.set(permission.id, { sessionID, assistantId, now, list })
    alpha.pushEvent({
      id: nextEventId(),
      type: 'permission.asked',
      location: { directory: alphaDir },
      data: permission,
    })
  }, 15)

  return { id: userId, sessionID, time: { created: now }, type: 'user', payload: { text }, delivery: 'queue' }
}

alpha.ctx.permission.reply = async (call) => {
  const requestID = call?.requestID
  alpha.state.replyCalls.push(call)
  const pending = pendingApprovals.get(requestID)
  if (!pending) return
  pendingApprovals.delete(requestID)
  const { sessionID, assistantId, now, list } = pending
  alpha.state.permissions.set(sessionID, [])
  alpha.pushEvent({
    id: nextEventId(),
    type: 'permission.replied',
    location: { directory: alphaDir },
    data: { sessionID, requestID, reply: call?.reply ?? 'once' },
  })
  setTimeout(() => {
    const replyText = call?.reply === 'reject' ? '命令已取消' : '命令执行完成'
    alpha.pushEvent({
      id: nextEventId(),
      type: 'session.text.delta',
      location: { directory: alphaDir },
      data: { sessionID, assistantMessageID: assistantId, ordinal: 0, delta: replyText },
    })
    list.push(assistantMessage(assistantId, {
      text: replyText,
      time: { created: now + 50, completed: now + 80 },
    }))
    alpha.pushEvent({
      id: nextEventId(),
      type: 'session.step.ended',
      location: { directory: alphaDir },
      data: { sessionID, assistantMessageID: assistantId },
    })
    alpha.pushEvent({
      id: nextEventId(),
      type: 'session.execution.succeeded',
      location: { directory: alphaDir },
      data: { sessionID },
    })
  }, 20)
}

const opts = {
  directory: runDir,
  env: { XDG_CONFIG_HOME: configHome },
}

const disposeAlpha = await plugin.setup(alpha.ctx, opts)
const disposeBeta = await plugin.setup(beta.ctx, opts)

process.stdout.write(`READY ${JSON.stringify({ alphaDir, betaDir })}\n`)

let closing = false
async function shutdown() {
  if (closing) return
  closing = true
  await disposeAlpha().catch(() => {})
  await disposeBeta().catch(() => {})
  process.exit(0)
}

process.on('SIGTERM', shutdown)
process.on('SIGINT', shutdown)
process.stdin.resume()
process.stdin.on('end', shutdown)
