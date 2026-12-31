import {
  cleanupDeadEndpoints, createApprovalArbiter, createRequestDedupe, runtimeDirectory, startTransport,
} from '@whalerein/app-server-kit'

import { createAttachments } from './src/attachments.js'
import { createIdentity } from './src/identity.js'
import { createWorkspaceImageRegistry } from './src/markdown-images.js'
import { createPreviewTrace } from './src/preview-trace.js'
import { DSH_PRODUCT } from './src/product.js'
import { createSessions } from './src/sessions.js'

export const name = 'dsh-app-server'
export const inject = ['profileContext']

function text(value, limit) {
  return typeof value === 'string' ? value.slice(0, limit) : ''
}

/**
 * Associate a native approval request with the durable `approval/asked` event
 * that names it. The audit id must not be reused by another approved item;
 * `hasItem` scans the arbiter's pending and settled receipts for that reason.
 */
function captureApproval({ session, request, hasItem }) {
  const events = typeof session?.snapshotEvents === 'function'
    ? session.snapshotEvents(Math.max(0, session.seq - 8)) ?? []
    : []
  const match = events.findLast(event => {
    const data = event?.data
    return event?.type === 'approval/asked' && data?.toolName === request.toolName &&
      (data.callId ?? '') === (request.callId ?? '') && (data.reason ?? '') === (request.reason ?? '') &&
      !hasItem(item => item.session_id === session.id && item.audit_id === data.id)
  })
  return {
    session_id: String(session.id),
    tool_name: text(request.toolName, 128),
    call_id: text(request.callId, 128),
    reason: text(request.reason, 512),
    ...(match ? { audit_id: match.data.id } : {}),
  }
}

export function apply(ctx, config = {}) {
  let closed = false
  let transport
  let sessions
  let previewTrace
  const mode = config.approvalMode ?? 'claim'
  if (mode !== 'claim' && mode !== 'delegate') throw new RangeError('invalid approvalMode')
  // Delegated approvals stay entirely in the local DSH approval chain.
  const approval = mode === 'claim'
    ? createApprovalArbiter({ ttlMs: config.approvalTtlMs, capture: captureApproval })
    : null
  // Only definite admission is replayable: an uncertain native outcome must be
  // retried, not reported as the original request's result.
  const dedupe = createRequestDedupe({
    ttlMs: 10 * 60_000,
    maxEntries: 1024,
    cacheable: result => result?.outcome === 'accepted',
  })
  if (approval) {
    ctx.on('approval/request', approval.requestApproval, { global: true, prepend: true })
  }
  let stopReady
  let starting

  async function start() {
    const identity = await createIdentity(ctx.get('profileContext'))
    if (closed) return
    previewTrace = createPreviewTrace()
    const workspaceImages = createWorkspaceImageRegistry()
    sessions = createSessions(ctx, {
      pendingQueueEnabled: config.pendingQueueEnabled,
      previewTrace,
      hasPendingApproval: approval ? sessionId => approval.hasPending(sessionId) : () => false,
      workspaceImages,
    })
    const hasSessionHistory = 'session.history' in sessions.methods || 'session.watch' in sessions.methods
    const attachments = createAttachments(
      ctx.get('attachments'),
      { workspaceImages: hasSessionHistory ? workspaceImages : null },
    )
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
    const directory = runtimeDirectory({ product: DSH_PRODUCT })
    // A crashed predecessor can leave a dead socket and token behind; cleanup
    // only removes entries that fail a connect probe (and never symlinks).
    await cleanupDeadEndpoints({ directory, product: DSH_PRODUCT })
    if (closed) return
    transport = await startTransport({
      product: DSH_PRODUCT,
      identity,
      methods,
      capabilities: [...capabilities],
      features,
      listen: config.listen,
      directory,
      dedupe,
      limits: config.limits,
    })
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
    dedupe.close()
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
