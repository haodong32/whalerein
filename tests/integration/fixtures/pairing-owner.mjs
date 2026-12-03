// Local test owner for the real Host runtime. Each case can authorize its own
// freshly issued invitations. A decision is made only after a proved FINISH
// appears in the Host's pending queue.
import { createHash } from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'

import { createInvitation, revokeDevice } from '../../../host/dsh/src/pairing.js'

export function pairingOwner(resolveHost, stateDirectory) {
  const intentPath = tokenHash => path.join(stateDirectory, `fixture-owner-${tokenHash}`)

  async function invite({ approve = true, futureField } = {}) {
    const host = resolveHost()
    if (!host?.security?.identity?.privateKey) throw new Error('owner Host unavailable')
    const fetchImpl = futureField === undefined ? undefined : (url, init) => fetch(url, {
      ...init,
      body: JSON.stringify({ ...JSON.parse(init.body), futureField }),
    })
    const invitation = await createInvitation({
      accessUrl: host.config.accessUrl || 'http://127.0.0.1:18080',
      hostId: host.config.hostId,
      privateKey: host.security.identity.privateKey,
      fetchImpl,
    })
    const token = new URL(invitation.pairingUri).searchParams.get('token')
    if (!token) throw new Error('invitation token unavailable')
    if (approve) {
      const tokenHash = createHash('sha256').update(token).digest('hex')
      fs.writeFileSync(intentPath(tokenHash), '', { mode: 0o600, flag: 'wx' })
    }
    return { ...invitation, token }
  }

  function reviewPending() {
    const host = resolveHost()
    if (!host?.access?.connected || !host.security?.pendingOwnerPairings || !host.store) return
    for (const request of host.security.pendingOwnerPairings()) {
      const staged = host.store.getPendingPeer(request.claimId)
      if (!/^[0-9a-f]{64}$/.test(staged?.tokenHash ?? '')) continue
      const intent = intentPath(staged.tokenHash)
      if (!fs.existsSync(intent)) continue
      host.security.decideOwnerPairing(request.claimId, true)
      fs.unlinkSync(intent)
    }
  }

  async function revoke(deviceId) {
    const host = resolveHost()
    if (!host) throw new Error('owner Host unavailable')
    const revoked = await host.revokeOwnerDevice(deviceId)
    const deadline = Date.now() + 8_000
    while (host.store.ownerRevocations().some(intent => intent.deviceId === deviceId)) {
      if (Date.now() >= deadline) throw new Error('owner revocation was not acknowledged')
      await delay(25)
    }
    return revoked
  }

  function currentGrant(deviceId) {
    const peer = resolveHost()?.store?.getPeerKey(deviceId)
    if (!peer?.grantId || !(peer.grantGeneration > 0)) throw new Error('fixture grant unavailable')
    return { deviceId, grantId: peer.grantId, grantGeneration: peer.grantGeneration }
  }

  async function sendRevocation(grant) {
    const host = resolveHost()
    return revokeDevice({
      ...grant,
      accessUrl: host.config.accessUrl || 'http://127.0.0.1:18080',
      hostId: host.config.hostId,
      privateKey: host.security.identity.privateKey,
    })
  }

  function pending() {
    return resolveHost().security.pendingOwnerPairings().map(({ claimId }) => claimId)
  }

  function decide(claimId, approved) {
    resolveHost().security.decideOwnerPairing(claimId, approved)
    return { recorded: true }
  }

  return { invite, reviewPending, revoke, currentGrant, sendRevocation, pending, decide }

}
