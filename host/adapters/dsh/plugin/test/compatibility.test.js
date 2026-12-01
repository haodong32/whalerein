import test from 'node:test'
import assert from 'node:assert/strict'

import { MIN_DSH_VERSION, assertDshSupport, compareDshVersions } from '../src/constants.js'

const ctx = {
  connection: { authenticatedUrl: () => 'http://127.0.0.1/?token=x' },
  webServer: { getOrigin: () => 'http://127.0.0.1' },
}

test('the supported DSH gate orders releases and prereleases', () => {
  assert.equal(compareDshVersions('0.2.2-rc.1', MIN_DSH_VERSION), 0)
  assert.ok(compareDshVersions('0.2.2', '0.2.2-rc.1') > 0)
  assert.ok(compareDshVersions('0.2.2-rc.10', '0.2.2-rc.2') > 0)
  assert.ok(compareDshVersions('0.2.1', MIN_DSH_VERSION) < 0)
  assert.ok(compareDshVersions('0.3.0', MIN_DSH_VERSION) > 0)
  assert.equal(compareDshVersions('v0.2.2+build', '0.2.2'), 0)
  assert.equal(compareDshVersions('unknown', MIN_DSH_VERSION), null)
})

test('plugin startup refuses an unsupported or unknown DSH version with a clear error', () => {
  assert.deepEqual(assertDshSupport({ version: '0.2.2-rc.1', ctx }), { version: '0.2.2-rc.1' })
  assert.deepEqual(assertDshSupport({ version: '0.3.0', ctx }), { version: '0.3.0' })
  assert.throws(
    () => assertDshSupport({ version: '0.2.1', ctx }),
    (error) => /requires DSH >= 0\.2\.2-rc\.1/.test(error.message) && /0\.2\.1/.test(error.message),
  )
  assert.throws(
    () => assertDshSupport({ version: 'unknown', ctx }),
    /requires DSH >= 0\.2\.2-rc\.1/,
  )
  assert.throws(
    () => assertDshSupport({ version: '0.2.2-rc.1', ctx: {} }),
    /authenticated web-peer surface/,
  )
  assert.throws(
    () => assertDshSupport({ version: '0.2.2-rc.1', ctx: { connection: {}, webServer: {} } }),
    /authenticated web-peer surface/,
  )
})
