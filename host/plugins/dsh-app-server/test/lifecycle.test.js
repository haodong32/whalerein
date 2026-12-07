import assert from 'node:assert/strict'
import test from 'node:test'

import { observeLifecycle } from '../src/lifecycle.js'

test('workspace warnings require the live Agent created during the exact native call', async () => {
  let onCreate
  let disposed = false
  const agents = new Map()
  const observer = observeLifecycle({
    on(name, callback) {
      assert.equal(name, 'agent/created')
      onCreate = callback
      return () => { disposed = true }
    },
    get(name) {
      assert.equal(name, 'agents')
      return agents
    },
  })
  const workspace = { id: 'workspace', sessionIds: [] }
  const child = { session: { id: 'child' } }
  const unrelated = { session: { id: 'other' } }
  agents.set('child', child)
  agents.set('other', unrelated)
  const recover = session_id => ({ session_id })
  const fault = sessionId => Object.assign(new Error('native attachment failed'), {
    code: 'session/workspace-attach-failed',
    details: { sessionId, workspaceId: 'workspace' },
  })

  const spoof = fault('other')
  await assert.rejects(observer.run(workspace, async () => {
    onCreate({ agent: child })
    throw spoof
  }, recover), error => error === spoof)

  const confirmed = await observer.run(workspace, async () => {
    await Promise.resolve()
    onCreate({ agent: child })
    throw fault('child')
  }, recover)
  assert.deepEqual(confirmed, { session_id: 'child', warning_code: 'workspace_attach_failed' })

  agents.delete('child')
  await assert.rejects(observer.run(workspace, () => {
    onCreate({ agent: child })
    throw fault('child')
  }, recover), { code: 'session/workspace-attach-failed' })
  assert.deepEqual(await observer.run(undefined, () => ({ session_id: 'normal' }), recover), { session_id: 'normal' })
  observer.close()
  assert.equal(disposed, true)
})
