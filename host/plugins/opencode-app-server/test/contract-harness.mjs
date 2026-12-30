/**
 * Real-plugin process harness for cross-process Rust ↔ JS App Server Protocol
 * v1 contract tests (`host/adapters/opencode/tests/contract.rs`).
 *
 * Boots the real `opencode-app-server` plugin attached to two workspaces in
 * one process, backed by an in-memory OpenCode v2 `ctx` that emits authentic
 * OpenCode v2 streaming, message, interrupt, and permission lifecycle events.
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
let permSeq = 1
let formSeq = 1
const pendingApprovals = new Map()
const pendingForms = new Map()
const runningTurns = new Map()

function wirePromptBehavior(fake, dir) {
  fake.ctx.session.prompt = async (call) => {
    const sessionID = call?.sessionID
    const list = fake.state.messages.get(sessionID) ?? []
    const userId = `msg_u${messageSeq++}`
    const assistantId = `msg_a${messageSeq++}`
    const now = 1_700_000_010_000 + messageSeq * 10
    const text = call?.text ?? ''
    list.push(userMessage(userId, text, { time: { created: now } }))
    fake.state.messages.set(sessionID, list)

    const requiresApproval = text.includes('运行命令') || text.includes('运行危险命令')
    const requiresQuestion = text.includes('再来一个问题')
    const isLongRunning = text.includes('长任务')
    setTimeout(() => {
      fake.pushEvent({
        id: nextEventId(),
        type: 'session.execution.started',
        location: { directory: dir },
        data: { sessionID },
      })
      fake.pushEvent({
        id: nextEventId(),
        type: 'session.inbox.delivered',
        location: { directory: dir },
        data: { sessionID, inboxID: userId },
      })

      if (requiresQuestion) {
        const formId = `frm_${formSeq++}`
        const form = {
          id: formId,
          sessionID,
          title: '下一个测试哪个能力？',
          fields: [
            {
              key: 'capability',
              type: 'string',
              title: '下一个测试哪个能力？',
              options: [
                { value: 'browser', label: 'In-app browser (Recommended)', description: '加载 browser skill' },
                { value: 'subagent', label: 'Subagent 委派', description: '启动子代理' },
              ],
              custom: true,
            },
          ],
        }
        pendingForms.set(formId, { fake, dir, sessionID, assistantId, now, list, form })
        fake.pushEvent({
          id: nextEventId(),
          type: 'form.created',
          location: { directory: dir },
          data: { form },
        })
        return
      }

      if (isLongRunning) {
        runningTurns.set(sessionID, { fake, dir, assistantId, now, list })
        fake.pushEvent({
          id: nextEventId(),
          type: 'session.text.delta',
          location: { directory: dir },
          data: { sessionID, assistantMessageID: assistantId, ordinal: 0, delta: '正在处理...' },
        })
        return
      }

      if (!requiresApproval) {
        const chunks = text.includes('新建会话')
          ? ['新会话', '已就绪']
          : ['已收到，', '一切正常。']
        fake.pushEvent({
          id: nextEventId(),
          type: 'session.text.delta',
          location: { directory: dir },
          data: { sessionID, assistantMessageID: assistantId, ordinal: 0, delta: chunks[0] },
        })
        setTimeout(() => {
          fake.pushEvent({
            id: nextEventId(),
            type: 'session.text.delta',
            location: { directory: dir },
            data: { sessionID, assistantMessageID: assistantId, ordinal: 0, delta: chunks[1] },
          })
          list.push(assistantMessage(assistantId, {
            text: chunks.join(''),
            time: { created: now + 20, completed: now + 40 },
          }))
          fake.pushEvent({
            id: nextEventId(),
            type: 'session.step.ended',
            location: { directory: dir },
            data: { sessionID, assistantMessageID: assistantId },
          })
          fake.pushEvent({
            id: nextEventId(),
            type: 'session.execution.succeeded',
            location: { directory: dir },
            data: { sessionID },
          })
        }, 25)
        return
      }

      const id = `perm_cmd_${permSeq++}`
      const cmd = text.includes('危险') ? 'rm -rf /tmp/demo' : 'ls -la'
      const permission = {
        id,
        sessionID,
        action: 'bash',
        resources: [cmd],
        save: [cmd],
        metadata: { command: cmd },
        source: { type: 'tool', id: `call_${id}`, messageID: assistantId },
      }
      fake.state.permissions.set(sessionID, [permission])
      pendingApprovals.set(permission.id, { fake, dir, sessionID, assistantId, now, list })
      fake.pushEvent({
        id: nextEventId(),
        type: 'permission.asked',
        location: { directory: dir },
        data: permission,
      })
    }, 15)

    return {
      data: {
        id: userId,
        sessionID,
        time: { created: now },
        type: 'user',
        payload: { text },
        delivery: 'queue',
      },
    }
  }

  fake.ctx.session.interrupt = async ({ sessionID }) => {
    fake.state.interruptCalls.push(sessionID)
    const active = runningTurns.get(sessionID)
    if (!active) return
    runningTurns.delete(sessionID)
    setTimeout(() => {
      active.fake.pushEvent({
        id: nextEventId(),
        type: 'session.execution.interrupted',
        location: { directory: active.dir },
        data: { sessionID },
      })
    }, 15)
  }

  fake.ctx.session.form = {
    async list({ sessionID }) {
      const items = []
      for (const entry of pendingForms.values()) {
        if (entry.sessionID === sessionID) items.push(entry.form)
      }
      return items
    },
    async reply({ sessionID, formID, answer }) {
      const pending = pendingForms.get(formID)
      if (!pending) return
      pendingForms.delete(formID)
      const { fake: owner, dir: ownerDir, assistantId, now, list } = pending
      owner.pushEvent({
        id: nextEventId(),
        type: 'form.replied',
        location: { directory: ownerDir },
        data: { id: formID, sessionID, answer },
      })
      setTimeout(() => {
        const chosen = answer?.capability ?? ''
        const replyText = `已选择：${chosen}`
        owner.pushEvent({
          id: nextEventId(),
          type: 'session.text.delta',
          location: { directory: ownerDir },
          data: { sessionID, assistantMessageID: assistantId, ordinal: 0, delta: replyText },
        })
        list.push(assistantMessage(assistantId, {
          text: replyText,
          time: { created: now + 50, completed: now + 80 },
        }))
        owner.pushEvent({
          id: nextEventId(),
          type: 'session.step.ended',
          location: { directory: ownerDir },
          data: { sessionID, assistantMessageID: assistantId },
        })
        owner.pushEvent({
          id: nextEventId(),
          type: 'session.execution.succeeded',
          location: { directory: ownerDir },
          data: { sessionID },
        })
      }, 20)
    },
    async cancel({ sessionID, formID }) {
      const pending = pendingForms.get(formID)
      if (!pending) return
      pendingForms.delete(formID)
      pending.fake.pushEvent({
        id: nextEventId(),
        type: 'form.cancelled',
        location: { directory: pending.dir },
        data: { id: formID, sessionID },
      })
    },
  }

  fake.ctx.permission.reply = async (call) => {
    const requestID = call?.requestID
    fake.state.replyCalls.push(call)
    const pending = pendingApprovals.get(requestID)
    if (!pending) return
    pendingApprovals.delete(requestID)
    const { fake: owner, dir: ownerDir, sessionID, assistantId, now, list } = pending
    owner.state.permissions.set(sessionID, [])
    owner.pushEvent({
      id: nextEventId(),
      type: 'permission.replied',
      location: { directory: ownerDir },
      data: { sessionID, requestID, reply: call?.decision ?? 'once' },
    })
    setTimeout(() => {
      const replyText = call?.decision === 'reject' ? '命令已取消' : '命令执行完成'
      owner.pushEvent({
        id: nextEventId(),
        type: 'session.text.delta',
        location: { directory: ownerDir },
        data: { sessionID, assistantMessageID: assistantId, ordinal: 0, delta: replyText },
      })
      list.push(assistantMessage(assistantId, {
        text: replyText,
        time: { created: now + 50, completed: now + 80 },
      }))
      owner.pushEvent({
        id: nextEventId(),
        type: 'session.step.ended',
        location: { directory: ownerDir },
        data: { sessionID, assistantMessageID: assistantId },
      })
      owner.pushEvent({
        id: nextEventId(),
        type: 'session.execution.succeeded',
        location: { directory: ownerDir },
        data: { sessionID },
      })
    }, 20)
  }
}

wirePromptBehavior(alpha, alphaDir)
wirePromptBehavior(beta, betaDir)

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
