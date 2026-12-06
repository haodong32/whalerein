// Container-owned check. All credentials come from the disposable scenario.
import assert from 'node:assert/strict'
import { randomBytes } from 'node:crypto'
import { createRequire } from 'node:module'
const require = createRequire(new URL('../../../../package.json', import.meta.url))
const mqtt = require('mqtt')

const url = 'mqtt://127.0.0.1:1883'
const hostId = 'probe-unregistered-host'
const token = process.env.WHALEREIN_HOST_PROVISIONING_TOKEN
// The old direct connector's draft probe is retired. Exercise the broker's
// current probe principal here so authentication stays separate from enrollment.
function connectProbe(password) {
  return mqtt.connectAsync(url, {
    clientId: `whalerein-probe-${randomBytes(16).toString('hex')}`,
    username: `probe:${hostId}`, password,
    protocolVersion: 5, clean: true, reconnectPeriod: 0, connectTimeout: 5000,
    properties: { sessionExpiryInterval: 0 },
  })
}

let client
try {
  assert.equal(typeof token, 'string')
  client = await connectProbe(token)
  client.on('error', () => {})
  await assert.rejects(connectProbe('incorrect-test-credential'), (error) => error.code === 0x87 || error.code === 0x86)
  // The broker plugin must deny topic operations, even for an authenticated probe.
  await assert.rejects(client.subscribeAsync(`whalerein/v1/h/${hostId}/request`, { qos: 1 }))
  await assert.rejects(client.publishAsync(`whalerein/v1/h/${hostId}/result`, '', { qos: 1 }))
  console.log('probe-login-ok')
} catch {
  console.error('probe-login-check-failed')
  process.exitCode = 1
} finally {
  if (client) await client.endAsync(true)
}
