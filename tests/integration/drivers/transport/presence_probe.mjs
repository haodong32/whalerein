// Container-owned presence helper for multi-principal transport cases.
//
// Modes keep the harness free of a Python WebSocket dependency:
//   hold <hostId> <credential>       keep one Host connection open
//   device <deviceId> <token>        connect as the Device, then disconnect
//
// Credentials are never printed. The endpoint always comes from the disposabl
// scenario.

import { connect } from '../support/ws.mjs'

const url = process.env.WHALEREIN_TEST_WS_URL ?? 'ws://127.0.0.1:18082/v1/ws'
const [mode, ...args] = process.argv.slice(2)

function fail(message, code = 3) {
  console.error(message)
  process.exit(code)
}

async function hold(hostId, credential) {
  try {
    const client = await connect({ url, kind: 'host', id: hostId, credential })
    console.log('probe ready')
    setTimeout(() => {
      client.close()
      process.exit(0)
    }, Number(process.env.WHALEREIN_PROBE_TIMEOUT_MS ?? 15000))
  } catch {
    fail('hold connect failed')
  }
}

async function device(deviceId, token) {
  try {
    const client = await connect({ url, kind: 'device', id: deviceId, credential: token })
    console.log('device ready')
    setTimeout(() => {
      client.close()
      process.exit(0)
    }, 300)
  } catch {
    fail('device connect failed')
  }
}

if (mode === 'hold' && args.length === 2) {
  await hold(args[0], args[1])
} else if (mode === 'device' && args.length === 2) {
  await device(args[0], args[1])
} else {
  fail('usage: presence_probe.mjs hold <hostId> <credential> | device <id> <token>', 2)
}
