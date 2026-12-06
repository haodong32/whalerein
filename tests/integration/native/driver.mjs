import { pairingOwner } from '../fixtures/pairing-owner.mjs'
// Test-only native setup and observations. Never part of the published connector.
import net from 'node:net'
import fs from 'node:fs'
import path from 'node:path'
import { pathToFileURL } from 'node:url'
import { createHash } from 'node:crypto'
import { collectProvenance } from './provenance.mjs'
import { createRequire } from 'node:module'
const installed = createRequire('/opt/native/node_modules/@deepseek-ai/dsh/package.json')
const { defineTool } = await import(installed.resolve('@deepseek-ai/dsh-tools'))
export const name = 'whalerein-native-driver'
export const inject = ['sessionController', 'sessions', 'settings', 'pluginManager', 'tools', 'approval', 'workspaceController', 'workspaceRegistry', 'userQuestions', 'agents', 'agentDefaultModel', 'llm']

export function apply(ctx) {
  const socketPath = process.env.WHALEREIN_NATIVE_SOCKET
  ctx.effect(() => {
    try { fs.unlinkSync(socketPath) } catch {}
    const cuts = new Map()
    let effects = 0
    let replayCommitCounter
    let deliveryPromptReplacement = null
    let deliveryServiceReplacement = null
    let deliveryManifestMutation = null
    const removeTool = ctx.tools.register(defineTool({
      name: 'native_fixture', description: 'Run the isolated approval fixture.', parameters: {},
      output: { schema: { type: 'integer' }, render: (_args, value) => [{ type: 'text', text: String(value) }] },
      async execute(_args, execution) {
        const decision = await ctx.approval.request({ agent: execution.agent, toolName: 'native_fixture',
          callId: execution.callId, reason: 'Native integration fixture', signal: execution.signal })
        if (decision === 'allowed-once' && !execution.signal.aborted) effects += 1
        return effects
      },
    }))
    const host = () => ctx.get('whalereinSettings')?.host
    const pairing = pairingOwner(host, process.env.WHALEREIN_NATIVE_STATE_DIR)
    const pairingTimer = setInterval(pairing.reviewPending, 25)
    pairingTimer.unref()
    // Structural probe helpers export event and field shapes only. Message
    // bodies, tool arguments and attachment names never leave the fixture.
    const sha = value => createHash('sha256').update(typeof value === 'string' ? value : Buffer.from(value)).digest('hex')
    const streamFrames = []
    // Transport counters describe what the running connector produced, not what
    // the fixture asked for. They are written next to the provenance record so
    // a failing case can separate "no preview generated" from "preview dropped".
    const transportCounters = {
      attached: false,
      events: {},
      live: { attempts: 0, accepted: 0, rejected: 0 },
      liveTargets: {},
      updatedAt: 0,
    }
    const traceDirectory = () => process.env.WHALEREIN_NATIVE_STATE_DIR || countersDirectory
    const countersPath = () => {
      const directory = traceDirectory()
      return directory ? path.join(directory, 'native-counters.json') : ''
    }
    let countersDirectory = ''
    let countersTimer = null
    const countersSnapshot = () => ({
      ...transportCounters,
      frames: streamFrames.length,
      framePhases: streamFrames.reduce((counts, frame) => {
        counts[frame.phase] = (counts[frame.phase] ?? 0) + 1
        return counts
      }, {}),
      at: Date.now(),
    })
    const attachTransportCounters = () => {
      if (transportCounters.attached) return true
      const current = host()
      if (!current?.adapter || typeof current.adapter.subscribeEvents !== 'function') return false
      current.adapter.subscribeEvents((event) => {
        const type = String(event?.type ?? 'unknown')
        transportCounters.events[type] = (transportCounters.events[type] ?? 0) + 1
        transportCounters.updatedAt = Date.now()
      })
      const access = current.access
      const original = access?.publishLive?.bind(access)
      if (typeof original === 'function') {
        access.publishLive = async (...args) => {
          transportCounters.live.attempts += 1
          const target = args[1]?.deviceId ?? ''
          const topic = typeof access.deviceLiveTopic === 'function' ? access.deviceLiveTopic(target) : ''
          const key = topic || ('device:' + String(target))
          transportCounters.liveTargets[key] = (transportCounters.liveTargets[key] ?? 0) + 1
          const accepted = await original(...args)
          if (accepted) transportCounters.live.accepted += 1
          else transportCounters.live.rejected += 1
          transportCounters.updatedAt = Date.now()
          return accepted
        }
      }
      transportCounters.attached = true
      transportCounters.updatedAt = Date.now()
      return true
    }
    {
      // The seeded process is replaced by one more boot, so the trace cannot be
      // started from the seed handler alone. The state directory arrives in the
      // process environment precisely so this timer survives every boot. The
      // first write is deferred so a slow or failing diagnostics path can never
      // delay the control socket that answers the boot probe.
      const directory = traceDirectory()
      if (directory) {
        setTimeout(() => {
          try {
            fs.mkdirSync(directory, { recursive: true })
            fs.writeFileSync(path.join(directory, 'native-provenance.json'), JSON.stringify(collectProvenance(), null, 2))
            countersTimer = setInterval(() => {
              attachTransportCounters()
              try { fs.writeFileSync(countersPath(), JSON.stringify(countersSnapshot(), null, 2)) } catch { /* diagnostics only */ }
            }, 500)
            countersTimer.unref?.()
          } catch { /* diagnostics only */ }
        }, 0).unref?.()
      }
    }
    ctx.on('agent/assistant-stream', notification => {
      const sessionId = notification?.agent?.session?.id
      const frame = notification?.frame
      if (typeof sessionId !== 'string' || !frame) return
      const entry = { sessionId, phase: frame.type, attemptDigest: sha(String(frame.attemptId ?? '')),
        revision: frame.revision ?? null, turn: frame.turn ?? null, step: frame.step ?? null }
      if (frame.type === 'chunk') {
        entry.recordIndex = frame.index ?? null
        entry.chunkType = frame.chunk?.type ?? null
        entry.blockType = frame.chunk?.blockType ?? frame.chunk?.block?.type ?? null
        entry.chunkIndex = frame.chunk?.index ?? null
      } else if (frame.type === 'end') {
        entry.outcomeKind = frame.outcome?.kind ?? null
        entry.outcomeEventType = frame.outcome?.eventType ?? null
      }
      streamFrames.push(entry)
      if (streamFrames.length > 4000) streamFrames.splice(0, streamFrames.length - 4000)
    }, { global: true })
    const server = net.createServer(socket => {
      let buffer = ''
      socket.on('data', chunk => {
        buffer += chunk
        if (buffer.length > 65536) { socket.destroy(); return }
        if (!buffer.includes('\n')) return
        const line = buffer.slice(0, buffer.indexOf('\n'))
        buffer = ''
        Promise.resolve().then(async () => {
          const { method, sessionId, itemId, deviceId, config, selection, timeoutMs, count, approve, futureField, grant, claimId } = JSON.parse(line)
          const signal = AbortSignal.timeout(15000)
          if (method === 'cycle-controller') {
            const raw = ctx.sessionController[Symbol.for('cordis.original')]
            const fiber = raw.ctx.fiber
            const parent = fiber.parent
            const Controller = fiber.runtime.callback
            const config = fiber.config
            globalThis.__whalereinCycle = {raw, host: host()}
            const resultFile = socketPath + '.controller-cycle'
            setTimeout(async () => {
              try {
                await fiber.dispose()
                fs.writeFileSync(resultFile, 'removed')
                await parent.plugin(Controller, config)
                fs.writeFileSync(resultFile, 'recreated')
              } catch {
                fs.writeFileSync(resultFile, 'failed')
              }
            }, 100)
            return {armed:true}
          }
          if (method === 'cycle-status') {
            const old = globalThis.__whalereinCycle
            return { newController: Boolean(old && ctx.sessionController[Symbol.for('cordis.original')] !== old.raw),
              newHost: Boolean(old?.host && host() && host() !== old.host) }
          }
          if (method === 'booted') return { ready: true }
          if (method === 'owner-invite') return pairing.invite({ approve, futureField })
          if (method === 'owner-revoke') return pairing.revoke(deviceId)
          if (method === 'owner-approval-state') return host()?.store?.getPendingPeer(claimId)?.approvalState ?? null
          if (method === 'owner-current-grant') return pairing.currentGrant(deviceId)
          if (method === 'owner-send-revocation') return pairing.sendRevocation(grant)
          if (method === 'effects') return { count: effects }
          if (method === 'install') {
            const result = await ctx.pluginManager.installBundle('/workspace/host/dsh')
            return { application: result.application, warnings: result.warnings?.length ?? 0 }
          }
          if (method === 'seed') {
            await ctx.settings.update('whalerein-dsh', config)
            if (typeof config?.state_dir === 'string' && config.state_dir !== '') {
              try {
                fs.mkdirSync(config.state_dir, { recursive: true })
                fs.writeFileSync(path.join(config.state_dir, 'native-provenance.json'), JSON.stringify(collectProvenance(), null, 2))
                countersDirectory = config.state_dir
                attachTransportCounters()
                if (countersTimer === null) {
                  countersTimer = setInterval(() => {
                    attachTransportCounters()
                    try { fs.writeFileSync(countersPath(), JSON.stringify(countersSnapshot(), null, 2)) } catch { /* diagnostics only */ }
                  }, 500)
                  countersTimer.unref?.()
                }
              } catch { /* diagnostics only */ }
            }
            return { seeded: true }
          }
          if (method === 'native-provenance') return collectProvenance()
          if (method === 'native-stats') {
            attachTransportCounters()
            return countersSnapshot()
          }
          if (method === 'connection-settings') {
            const row = ctx.settings.describe({redactSecrets: true}).find((value) => value.ns === 'whalerein-dsh')
            const service = row?.user?.service
            return {service: ['whalerein_cloud', 'custom', 'standalone'].includes(service) ? service : null}
          }
          if (method === 'ready') {
            const status = ctx.get('whalereinSettings')?.snapshot()
            return { available: status?.available === true, connected: status?.connected === true,
              source: status?.diagnostics?.dshAvailable === true,
              replayPending: status?.diagnostics?.revocationsPending !== false }
          }
          if (method === 'workspace') {
            await ctx.workspaceController.create({ path: process.cwd() })
            return { ready: true }
          }
          if (method === 'session-count') return { count: (await ctx.sessionController.list({}, signal)).items.length }
          if (method === 'test-enable-fork') {
            const adapter = host().adapter
            const describe = adapter.describe.bind(adapter)
            const describeHost = adapter.describeHostCapabilities.bind(adapter)
            adapter.describe = () => { const result = describe(); return {...result, capabilities:[...new Set([...(result.capabilities ?? []), 'session-fork'])]} }
            adapter.describeHostCapabilities = async () => ({...(await describeHost()), session_fork:true})
            return {enabled:true}
          }
          if (method === 'arm-fork-attach-fault') {
            const result = await ctx.workspaceController.create({path:process.cwd()})
            const workspace = ctx.workspaceRegistry.get(result.workspace.workspaceId)
            await workspace.attachSession(sessionId)
            const attach = workspace.attachSession
            workspace.attachSession = async (...args) => { workspace.attachSession = attach; throw new Error('injected fixture fault') }
            return {armed:true}
          }
          if (method === 'test-enable-create') {
            host().adapter.describeHostCapabilities = async () => ({session_create:true})
            return {enabled:true}
          }
          if (method === 'workspace-id') {
            const {workspace} = await ctx.workspaceController.create({path:process.cwd()})
            return {workspaceId:workspace.workspaceId}
          }
          if (method === 'test-fail-next-attachment') {
            const {workspace} = await ctx.workspaceController.create({path:process.cwd()})
            const entity = ctx.workspaceRegistry.get(workspace.workspaceId)
            const original = entity.attachSession
            entity.attachSession = async (...args) => { entity.attachSession = original; throw new Error('synthetic attachment failure') }
            return {armed:true}
          }
          if (method === 'create-preferred') return host().adapter.executeHost({create_session:{preferred_session_id:sessionId}})
          if (method === 'create') return ctx.sessionController.create({ cwd: process.cwd() })
          if (method === 'model-catalog') return host().adapter.listModels()
          if (method === 'model-select-local') return ctx.sessionController.selectModel({ sessionId, provider: selection.provider, model: selection.model })
          if (method === 'start') return host().adapter.sendUserMessage(sessionId, 'native integration fixture')
          if (method === 'arm-delivery-manifest-mutation') {
            const file = installed.resolve('@deepseek-ai/dsh-api-session-controller/package.json')
            const original = fs.readFileSync(file)
            const backup = `${file}.whalerein-test-backup`
            deliveryManifestMutation = {file, original, backup}
            try {
              if (config?.kind === 'missing') fs.renameSync(file, backup)
              else {
                const manifest = JSON.parse(original.toString('utf8'))
                manifest.version = '0.2.2-rc.2'
                fs.writeFileSync(file, JSON.stringify(manifest))
              }
              return {armed: true}
            } catch (error) {
              fs.writeFileSync(file, original)
              fs.rmSync(backup, {force: true})
              deliveryManifestMutation = null
              throw error
            }
          }
          if (method === 'restore-delivery-manifest') {
            const mutation = deliveryManifestMutation
            if (!mutation) return {restored: false}
            fs.writeFileSync(mutation.file, mutation.original)
            fs.rmSync(mutation.backup, {force: true})
            deliveryManifestMutation = null
            return {restored: true}
          }
          if (method === 'arm-delivery-service-replacement') {
            const modulePath = installed.resolve('@deepseek-ai/dsh-api-session-controller')
            const root = path.dirname(path.dirname(modulePath))
            const temp = fs.mkdtempSync('/tmp/dsh-controller-copy-')
            try {
              fs.cpSync(root, path.join(temp, 'controller'), {recursive: true})
              fs.symlinkSync('/opt/native/node_modules', path.join(temp, 'node_modules'), 'dir')
              const {SessionController} = await import(pathToFileURL(path.join(temp, 'controller', 'lib', 'index.js')).href)
              const adapter = host().adapter
              const previous = adapter.ctx
              const source = previous.sessionController
              const raw = Object.create(SessionController.prototype)
              raw.ctx = {fiber: {runtime: {callback: SessionController}}}
              raw.list = source.list.bind(source)
              const service = new Proxy(raw, {get(target, key, receiver) {
                return key === Symbol.for('cordis.original') ? target : Reflect.get(target, key, receiver)
              }})
              adapter.ctx = new Proxy(previous, {get(target, key, receiver) {
                return key === 'sessionController' ? service : Reflect.get(target, key, receiver)
              }})
              deliveryServiceReplacement = {adapter, previous, temp}
              return {armed: true}
            } catch (error) {
              fs.rmSync(temp, {recursive: true, force: true})
              throw error
            }
          }
          if (method === 'restore-delivery-service') {
            const replacement = deliveryServiceReplacement
            if (!replacement) return {restored: false}
            replacement.adapter.ctx = replacement.previous
            fs.rmSync(replacement.temp, {recursive: true, force: true})
            deliveryServiceReplacement = null
            return {restored: true}
          }
          if (method === 'arm-delivery-prompt-replacement') {
            const raw = ctx.sessionController[Symbol.for('cordis.original')]
            const descriptor = Object.getOwnPropertyDescriptor(raw, 'prompt')
            let calls = 0
            raw.prompt = async () => { calls++; return {accepted: true} }
            deliveryPromptReplacement = {raw, descriptor, count: () => calls}
            return {armed: true}
          }
          if (method === 'delivery-prompt-replacement-status') {
            return {calls: deliveryPromptReplacement?.count() ?? 0}
          }
          if (method === 'restore-delivery-prompt') {
            const replacement = deliveryPromptReplacement
            if (!replacement) return {restored: false}
            if (replacement.descriptor) Object.defineProperty(replacement.raw, 'prompt', replacement.descriptor)
            else delete replacement.raw.prompt
            deliveryPromptReplacement = null
            return {restored: true}
          }
          if (method === 'enable-delivery-for-test') {
            host().adapter.deliveryModes = ['START_IF_IDLE', 'ENQUEUE_AFTER_RUN', 'STEER']
            return { enabled: true }
          }
          if (method === 'inbox-metadata') {
            const state = await ctx.sessionController.state({ sessionId }, signal)
            return { ids: (state.queue ?? []).map(item => item.rpcId).filter(Boolean) }
          }
          if (method === 'queue-add') {
            await host().adapter.sendUserMessage(sessionId, 'pending fixture')
            return {accepted:true}
          }
          if (method === 'gx-fail-session-list') { const a=host().adapter; gxOriginalSessionList=a.listSessions; a.listSessions=async()=>{throw new Error('synthetic source unavailable')}; return {armed:true} }
          if (method === 'gx-restore-session-list') { if(gxOriginalSessionList){host().adapter.listSessions=gxOriginalSessionList;gxOriginalSessionList=null};return {restored:true} }
          if (method === 'gx-enable-multihost-queue') { host().adapter.config.pendingQueueEnabled = true; return {enabled:true} }
          if (method === 'arm-pair-commit-replay-count') {
            const security=host().security, original=security.handlePairingClaim.bind(security), counter={calls:0}
            replayCommitCounter=counter
            security.handlePairingClaim=(input)=>{if(input.claim?.phase==='PAIRING_PHASE_COMMIT') counter.calls++;return original(input)}
            return {armed:true}
          }
          if (method === 'pair-commit-replay-count') return {calls:replayCommitCounter?.calls ?? 0}
          if (method === 'gx-revoke-host-grant') { await pairing.revoke(deviceId); return {revoked:true} }
          if (method === 'channel-revoke-peer') { const result=host().security.forgetPairedDevice(deviceId);return {revoked:Boolean(result?.applied?.includes(deviceId))} }
          if (method === 'queue-read') {
            host().adapter.config.pendingQueueEnabled = true
            const queue = await host().adapter.readPendingQueue(sessionId)
            return {available:queue.available,running:queue.running,items:queue.items.map(item=>({id:item.item_id,placement:item.placement,actions:item.actions,fixtureText:item.blocks.some(block=>block.text?.text==='replacement fixture'),laterText:item.blocks.some(block=>block.text?.text==='later fixture'),attachments:item.blocks.filter(block=>block.attachment).map(block=>({mediaType:block.attachment.media_type,name:block.attachment.name,size:block.attachment.size,available:block.attachment.available}))}))}
          }
          if (method === 'queue-edit' || method === 'queue-remove' || method === 'queue-promote') {
            host().adapter.config.pendingQueueEnabled = true
            const queue = await host().adapter.readPendingQueue(sessionId)
            const item = queue.items.find(item=>item.actions.includes(method === 'queue-edit' ? 'EDIT' : method === 'queue-remove' ? 'REMOVE' : 'PROMOTE'))
            if (!item) throw new Error('eligible item missing')
            await host().adapter.updatePendingQueue(sessionId,{item_id:item.item_id,action:method === 'queue-edit' ? 'EDIT' : method === 'queue-remove' ? 'REMOVE' : 'PROMOTE',text:'replacement fixture'})
            return {accepted:true,id:item.item_id}
          }
          if (method === 'watches') return host().events.describe().watches
          if (method === 'state') {
            const value = await ctx.sessionController.state({ sessionId }, signal)
            return { running: value.running, active: value.active, queueKnown: value.queue !== null, queueCount: value.queue?.length ?? null, pendingInputCount: value.pendingInput?.length ?? 0 }
          }
          if (method === 'native-wait') {
            const result = await ctx.sessionController.wait({ sessionId, timeoutMs }, signal)
            return { reason: result.reason, active: result.state.active, running: result.state.running,
              queueAvailable: result.state.queue !== null, pendingInput: result.state.pendingInput }
          }
          if (method === 'events') {
            const events = ctx.sessions.get(sessionId)?.snapshotEvents?.()
            if (!Array.isArray(events)) throw new Error('session not hot')
            return { types: events.map(event => event.type),
              decisions: events.filter(event => event.type === 'approval/decided').map(event => event.data.outcome) }
          }
          if (method === 'cut-start' || method === 'cut-next') {
            const saved = cuts.get(sessionId)
            if (method === 'cut-next' && !saved) throw new Error('cut missing')
            const page = await host().adapter.readHistory(sessionId, {
              snapshot: true, max_messages: 1, max_bytes: 4096,
              ...(method === 'cut-next' ? { after_cursor: saved.after, cut_cursor: saved.cut } : {}),
            })
            const value = { after: page.batch.to_cursor, cut: page.cut_cursor,
              ids: [...(method === 'cut-next' ? saved.ids : []), ...page.batch.changes.map(c => c.message.message_id)] }
            cuts.set(sessionId, value)
            return { complete: page.complete, ids: value.ids, cut: value.cut }
          }
          throw new Error('unknown fixture operation')
        }).then(result => socket.end(JSON.stringify({ ok: true, result }) + '\n'), () => {
          // Do not export native errors, request contents, config or credentials.
          socket.end(JSON.stringify({ ok: false, code: 'native_operation_failed' }) + '\n')
        })
      })
    })
    server.listen(socketPath, () => fs.chmodSync(socketPath, 0o600))
    return async () => {
      clearInterval(pairingTimer)
      removeTool?.()
      await new Promise(resolve => server.close(resolve))
      try { fs.unlinkSync(socketPath) } catch {}
    }
  })
}
