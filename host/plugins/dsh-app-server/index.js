import { createArbiter } from './src/arbiter.js'
import { createAttachments } from './src/attachments.js'
import { createIdentity } from './src/identity.js'
import { createSessions } from './src/sessions.js'
import { startTransport } from './src/transport.js'
import { createPreviewTrace } from './src/preview-trace.js'

export const name = 'dsh-app-server'
export const inject = ['profileContext']

export function apply(ctx, config = {}) {
  let closed = false
  let transport
  let sessions
  let previewTrace
  const mode = config.approvalMode ?? 'claim'
  if (mode !== 'claim' && mode !== 'delegate') throw new RangeError('invalid approvalMode')
  // Delegated approvals stay entirely in the local DSH approval chain.
  const approval = mode === 'claim' ? createArbiter({ ttlMs: config.approvalTtlMs }) : null
  if (approval) {
    ctx.on('approval/request', approval.requestApproval, { global: true, prepend: true })
  }
  let stopReady
  let starting

  async function start() {
    const identity = await createIdentity(ctx.get('profileContext'))
    if (closed) return
    previewTrace = createPreviewTrace()
    sessions = createSessions(ctx, {
      pendingQueueEnabled: config.pendingQueueEnabled,
      previewTrace,
      hasPendingApproval: approval ? sessionId => approval.hasPending(sessionId) : () => false,
    })
    const attachments = createAttachments(ctx.get('attachments'))
    const methods = { ...sessions.methods, ...attachments }
    const capabilities = new Set([...sessions.capabilities, ...Object.keys(methods)])
    const features = { ...sessions.features, attachments: 'attachment.open' in attachments }
    if (features.attachments) capabilities.add('attachment')
    if (approval && typeof ctx.get('approval')?.request === 'function') {
      for (const [method, callback] of Object.entries(approval.methods)) {
        methods[method] = callback
        capabilities.add(method)
      }
      capabilities.add('approval')
    }
    transport = await startTransport({ identity, methods, capabilities: [...capabilities], features, listen: config.listen })
  }

  function begin() {
    starting = start()
    return starting
  }

  ctx.effect(() => async () => {
    closed = true
    stopReady?.()
    await starting?.catch(() => {})
    approval?.close()
    sessions?.close()
    await transport?.close()
    await previewTrace?.close()
  })
  const ready = ctx.get('appReady')
  if (ready) {
    stopReady = ready.onReady(() => {
      void begin().catch(error => ctx.get('logger')?.warn?.('DSH app server startup failed: %s', error.message))
    })
  } else {
    return begin()
  }
}
