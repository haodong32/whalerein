// Only a bounded stage code leaves the case-owned DSH browser.
import fs from 'node:fs'
import assert from 'node:assert/strict'
import { createRequire } from 'node:module'

const require = createRequire(import.meta.url)
const { chromium, expect } = require('/opt/native/node_modules/playwright/test')
const input = JSON.parse(fs.readFileSync(0, 'utf8'))
let stage = 'launch'
let browser
try {
  browser = await chromium.launch({
    headless: true, executablePath: process.env.WHALEREIN_CHROMIUM_PATH || undefined,
    args: ['--no-sandbox', '--disable-dev-shm-usage'],
  })
  const context = await browser.newContext({ locale: 'en-US', viewport: { width: 1280, height: 900 } })
  const page = await context.newPage()
  page.setDefaultTimeout(15000)
  stage = 'web-ready'
  await page.goto(input.url, { waitUntil: 'domcontentloaded' })

  if (input.action === 'app-server-owner-boundary') {
    stage = 'app-server-owner-boundary'
    await page.locator('[data-slot="sidebar.settings"]').getByRole('button').first().click()
    await page.getByRole('menuitem', { name: /^Settings$|^设置$/ }).click()
    await expect(page.getByRole('button', { name: 'WhaleRein', exact: true })).toHaveCount(0)
    await expect(page.getByRole('button', { name: /Create invitation|Revoke pairing/ })).toHaveCount(0)
  } else {
    assert.equal(input.action, 'claim-owner')
    stage = 'session-open'
    const workspace = page.locator('[data-row-key^="workspace:"]').first()
    await workspace.waitFor()
    await workspace.hover()
    await workspace.getByRole('button', { name: /New session in|中新建会话/ }).click()
    const row = page.locator('[data-row-key^="session:"][aria-selected=true]')
    await row.waitFor()
    const sessionId = (await row.getAttribute('data-row-key')).slice('session:'.length)
    assert(sessionId.length > 0)
    fs.writeFileSync(input.readyFile + '.tmp', JSON.stringify({ sessionId }), { mode: 0o600 })
    fs.renameSync(input.readyFile + '.tmp', input.readyFile)

    stage = 'native-prompt'
    await expect.poll(() => fs.existsSync(input.pendingFile), { timeout: 20000 }).toBe(true)
    await page.getByText('synthetic approval turn', { exact: true }).first().waitFor()
    fs.writeFileSync(input.promptFile, 'prompt-visible', { mode: 0o600 })

    stage = 'local-approval'
    const approval = page.locator('[data-approval-key]')
    // This profile's browser observes the turn while the App Server owns the approval.
    await expect(approval).toHaveCount(0)
    fs.writeFileSync(input.checkedFile, 'checked', { mode: 0o600 })
    await expect.poll(() => fs.existsSync(input.doneFile), { timeout: 20000 }).toBe(true)
    stage = 'remote-settlement'
    await expect(approval).toHaveCount(0)
  }
  process.stdout.write(JSON.stringify({ ok: true }))
} catch {
  process.stdout.write(JSON.stringify({ ok: false, stage }))
  process.exitCode = 1
} finally {
  await browser?.close()
}
