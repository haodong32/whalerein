import assert from 'node:assert/strict';
import { readFile, readdir } from 'node:fs/promises';
import { join } from 'node:path';
import { after, before, test } from 'node:test';
import { expect } from '@playwright/test';
import { openPage, startHarness } from './harness.mjs';

let harness;

before(async () => {
  harness = await startHarness();
});

after(async () => {
  await harness?.close();
});

async function windowTest(
  t,
  { route = '/settings', colorScheme = 'light', owner, scenario, debug, pairing } = {}
) {
  const { context, page } = await openPage(harness.browser, {
    colorScheme,
    viewport: { width: 520, height: 544 },
    permissions: ['clipboard-read', 'clipboard-write']
  });
  t.after(() => context.close());
  const params = new URLSearchParams();
  if (scenario) params.set('scenario', scenario);
  if (owner) params.set('owner', owner);
  if (pairing) params.set('pairing', pairing);
  if (debug) params.set('debug', '1');
  await page.goto(`${harness.baseURL}/?${params}#${route}`);
  await page.waitForFunction(() => Boolean(window.__whaleReinHubMock));
  return page;
}

function calls(page, name) {
  return page.evaluate(
    (command) => window.__whaleReinHubMock.calls.filter((call) => call.command === command),
    name
  );
}

async function waitForCall(page, name, args) {
  await expect.poll(async () => (await calls(page, name)).at(-1)?.args ?? null).toEqual(args);
}

function button(page, name) {
  return page.getByRole('button', { name, exact: true });
}

for (const colorScheme of ['light', 'dark']) {
  test(`AC-01/03/10 browser sign-in, system appearance and connected account in ${colorScheme}`, async (t) => {
    const page = await windowTest(t, { colorScheme, scenario: 'signed-out' });
    await expect(page.getByRole('heading', { name: 'Sign in to WhaleRein' })).toBeVisible();
    await expect(page.locator('html')).not.toHaveAttribute('data-theme');
    assert.equal(
      (await page.getByRole('heading', { name: 'WhaleRein Hub', exact: true }).boundingBox())
        .height,
      1,
      'the accessible heading does not duplicate the OS titlebar'
    );
    assert.equal((await page.locator('footer').boundingBox()).height, 32);
    assert.equal(
      await page.locator('html').evaluate((element) => getComputedStyle(element).colorScheme),
      colorScheme
    );
    await expect(page.getByRole('button', { name: /theme|appearance/i })).toHaveCount(0);
    await expect(button(page, 'Advanced')).toBeVisible();
    await button(page, 'Sign in with browser').click();
    await expect(page.getByRole('heading', { name: 'Continue in your browser' })).toBeVisible();
    assert.equal((await calls(page, 'begin_cloud_sign_in')).length, 1);
    await waitForCall(page, 'open_browser', { url: 'https://identity.example.test/activate' });
    await button(page, 'Reopen browser').click();
    await waitForCall(page, 'open_external_url', { url: 'https://identity.example.test/activate' });
    await expect(button(page, 'Copy link')).toHaveCount(0);
    await expect(button(page, 'Copy code')).toHaveCount(0);
    await page.evaluate(() => window.__whaleReinHubMock.setSignInState('signedIn'));
    await expect(page.getByText('operator@example.test', { exact: true })).toBeVisible();
    await expect(button(page, 'Sign out')).toBeVisible();
    await expect(page.getByText(/waiting for browser|restart whaleRein/i)).toHaveCount(0);
  });

  test(`AC-11/12/13 Account, icon and grouped material in ${colorScheme}`, async (t) => {
    const page = await windowTest(t, { colorScheme, scenario: 'cloud', owner: 'devices' });
    const account = page.getByRole('region', { name: 'Account' });
    await expect(account.getByText('operator@example.test')).toBeVisible();
    await expect(account.getByRole('img')).toHaveCount(0);
    await expect(account.getByText(/workspace|connected ·/i)).toHaveCount(0);
    await expect(page.getByRole('img', { name: 'DeepSeek' })).toBeVisible();
    await expect(page.getByRole('img', { name: 'OpenAI Codex' })).toBeVisible();
    await expect(page.locator('li.agent .status-dot')).toHaveCount(2);
    assert.equal(
      await page.locator('html').evaluate((element) => getComputedStyle(element).backgroundColor),
      colorScheme === 'light' ? 'rgb(234, 237, 241)' : 'rgb(32, 32, 32)'
    );
    const style = await button(page, 'Sign out').evaluate((element) => {
      const css = getComputedStyle(element);
      return { border: css.borderTopWidth, fill: css.backgroundImage, highlight: css.boxShadow };
    });
    assert.equal(style.border, '0px');
    assert.match(style.highlight, /inset/);
    if (colorScheme === 'light') {
      assert.match(style.fill, /rgba\(29, 39, 54, 0\.05\)/);
      const group = await account
        .locator('.inset-group')
        .evaluate((element) => getComputedStyle(element).backgroundImage);
      assert.match(group, /rgba\(255, 255, 255, 0\.88\).+rgba\(255, 255, 255, 0\.7\)/);
    }
    await expect(
      page.getByRole('region', { name: 'Devices' }).getByText('Work phone')
    ).toBeVisible();
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth), 520);
  });
}

test('AC-02/15 cancel sign-in checks confirmation and timeout allows retry', async (t) => {
  const page = await windowTest(t, { scenario: 'signed-out' });
  await button(page, 'Sign in with browser').click();
  await page.evaluate(() => window.__whaleReinHubMock.setNativeConfirmation(false));
  await button(page, 'Cancel').click();
  await waitForCall(page, 'confirm_native', {
    title: 'Cancel sign-in?',
    message: 'You can sign in again at any time.'
  });
  await expect(page.getByRole('heading', { name: 'Continue in your browser' })).toBeVisible();
  assert.equal((await calls(page, 'cancel_cloud_sign_in')).length, 0);
  await page.evaluate(() => window.__whaleReinHubMock.setNativeConfirmation(true));
  await button(page, 'Cancel').click();
  await expect(page.getByText('Sign-in cancelled.')).toBeVisible();
  await button(page, 'Sign in with browser').click();
  await page.evaluate(() =>
    window.__whaleReinHubMock.setSignInState('error', 'Sign-in timed out. Try again.')
  );
  await expect(page.getByText('Sign-in timed out. Try again.')).toBeVisible();
  await expect(button(page, 'Sign in with browser')).toBeEnabled();
});

test('AC-05/23 Session expiry preserves enabled Agents on state event', async (t) => {
  const page = await windowTest(t, { scenario: 'cloud', owner: 'devices' });
  const sharing = page.getByRole('switch', { name: 'Remote control for DSH · web' });
  await expect(sharing).toBeChecked();
  await page.evaluate(() => window.__whaleReinHubMock.setSignInState('expired'));
  await expect(page.getByText('Session expired', { exact: true })).toBeVisible({ timeout: 1000 });
  await expect(button(page, 'Sign in')).toBeVisible();
  await expect(sharing).toBeChecked();
  await expect(sharing).toBeDisabled();
});

test('AC-06/15/24 sign-out confirms live device impact and completes if disable is unavailable', async (t) => {
  const page = await windowTest(t, { scenario: 'cloud', owner: 'devices' });
  await page.evaluate(() => window.__whaleReinHubMock.setNativeConfirmation(false));
  await button(page, 'Sign out').click();
  await waitForCall(page, 'confirm_native', {
    title: 'Sign out of WhaleRein?',
    message: 'Remote access on this computer will stop. 2 connected devices will disconnect.'
  });
  assert.equal((await calls(page, 'sign_out_cloud')).length, 0);
  await page.evaluate(() => {
    window.__whaleReinHubMock.setNativeConfirmation(true);
    window.__whaleReinHubMock.setRemoteDisableUnavailable();
  });
  await button(page, 'Sign out').click();
  await expect(button(page, 'Sign in with browser')).toBeVisible();
  assert.equal((await calls(page, 'sign_out_cloud')).length, 1);
  await waitForCall(page, 'alert_native', { title: 'Host disable unavailable' });
});

test('AC-07/14/15/20/24 Advanced hot-applies Standalone mode and focuses the unset relay', async (t) => {
  const page = await windowTest(t, { scenario: 'cloud', owner: 'devices' });
  await expect(button(page, 'Switch to Standalone')).toHaveCount(0);
  await button(page, 'Advanced').click();
  await expect(page).toHaveURL(/#\/advanced$/);
  for (const name of ['Connection', 'Host', 'Diagnostics']) {
    await expect(page.getByRole('heading', { name, exact: true })).toBeVisible();
  }
  await expect(button(page, 'Copy Host ID')).toBeVisible();
  await button(page, 'Export').click();
  await expect.poll(async () => (await calls(page, 'export_diagnostics')).length).toEqual(1);
  await button(page, 'Open folder').click();
  await expect.poll(async () => (await calls(page, 'open_logs_folder')).length).toEqual(1);
  await page.evaluate(() => window.__whaleReinHubMock.setNativeConfirmation(false));
  await button(page, 'Switch to Standalone').click();
  assert.equal((await calls(page, 'switch_service_mode')).length, 0);
  await expect(page.getByLabel('Relay address')).toHaveCount(0);
  await page.evaluate(() => window.__whaleReinHubMock.setNativeConfirmation(true));
  await button(page, 'Switch to Standalone').click();
  await waitForCall(page, 'switch_service_mode', {
    mode: 'standalone',
    cloudEnvironment: 'production'
  });
  const relay = page.getByLabel('Relay address');
  await expect(relay).toBeFocused();
  await expect(page.getByText('Relay address unset')).toBeVisible();
  await relay.fill('invalid');
  await button(page, 'Apply').click();
  await expect(page.getByRole('alert')).toContainText('Enter a valid relay address.');
  await relay.fill('relay.example.test:1883');
  await button(page, 'Apply').click();
  await waitForCall(page, 'set_standalone_relay', { address: 'relay.example.test:1883' });
  await expect(relay).toHaveValue('relay.example.test:1883');
  await expect(page.getByText('Relay address unset')).toHaveCount(0);
  await button(page, 'Use Cloud').click();
  await waitForCall(page, 'switch_service_mode', { mode: 'cloud', cloudEnvironment: 'production' });
  await expect(relay).toHaveCount(0);
});

test('AC-09 production hides the environment control and debug can switch environments', async (t) => {
  const production = await windowTest(t, { scenario: 'cloud' });
  await expect(button(production, 'Sign out')).toBeVisible();
  await expect(production.getByText('DEBUG', { exact: true })).toHaveCount(0);
  const debug = await windowTest(t, { debug: true, scenario: 'cloud', colorScheme: 'dark' });
  await expect(debug.getByText('DEBUG', { exact: true })).toBeVisible();
  const environment = debug.getByLabel('Cloud environment');
  await expect(environment).toHaveValue('staging');
  await environment.selectOption('local');
  await waitForCall(debug, 'switch_service_mode', { mode: 'cloud', cloudEnvironment: 'local' });
  await expect(button(debug, 'Sign in with browser')).toBeVisible();
});

test('AC-15 Standalone device revocation requires a native confirmation', async (t) => {
  const page = await windowTest(t, { scenario: 'standalone', owner: 'devices' });
  await page.evaluate(() => window.__whaleReinHubMock.setNativeConfirmation(false));
  await button(page, 'Revoke access for Work phone').click();
  await waitForCall(page, 'confirm_native', {
    title: 'Revoke device access?',
    message: 'Work phone must pair again before it can reconnect.'
  });
  assert.equal((await calls(page, 'revoke_device')).length, 0);
  await page.evaluate(() => window.__whaleReinHubMock.setNativeConfirmation(true));
  await button(page, 'Revoke access for Work phone').click();
  await waitForCall(page, 'revoke_device', { deviceId: 'phone-1' });
  await expect(page.getByText('iOS · Revoked')).toBeVisible();
});

test('AC-16 Hub source contains no WebView alert dialog or custom appearance control', async () => {
  const sourceRoot = join(harness.packageRoot, 'src');
  const files = await readdir(sourceRoot, { recursive: true });
  for (const file of files.filter((path) => path.endsWith('.svelte'))) {
    const source = await readFile(join(sourceRoot, file), 'utf8');
    assert.doesNotMatch(source, /AlertDialog|WindowHeader|ThemeButton/, file);
  }
});

test('AC-19 Pairing uses a native confirmation and retains the invitation if cancelled', async (t) => {
  const page = await windowTest(t, { route: '/pairing', scenario: 'standalone', pairing: 'link' });
  await expect(page.getByRole('img', { name: 'Pairing QR code' })).toBeVisible();
  await page.evaluate(() => window.__whaleReinHubMock.setNativeConfirmation(false));
  await button(page, 'Cancel pairing').click();
  await expect.poll(async () => (await calls(page, 'confirm_native')).length).toEqual(1);
  await expect(page.getByRole('img', { name: 'Pairing QR code' })).toBeVisible();
  assert.equal((await calls(page, 'cancel_standalone_pairing')).length, 0);
  await page.evaluate(() => window.__whaleReinHubMock.setNativeConfirmation(true));
  await button(page, 'Cancel pairing').click();
  await expect(page.getByText('This window is closed')).toBeVisible();
  assert.equal((await calls(page, 'cancel_standalone_pairing')).length, 1);
});

test('AC-19 Codex setup expands inline and supplies copyable commands', async (t) => {
  const page = await windowTest(t, { scenario: 'codex-setup' });
  await button(page, 'Connect Codex').click();
  await expect(page.getByText('Open Codex with the shared App Server.')).toBeVisible();
  await expect(page.getByRole('alertdialog')).toHaveCount(0);
  await page.getByText('Manual setup commands', { exact: true }).click();
  await button(page, 'Copy Codex CLI command').click();
  assert.match(await page.evaluate(() => navigator.clipboard.readText()), /codex --remote/);
  await button(page, 'Close setup').click();
  await expect(button(page, 'Copy Codex CLI command')).toHaveCount(0);
});

test('AC-24 Agent context menu copies the existing Agent ID without enabling Forget', async (t) => {
  const page = await windowTest(t, { scenario: 'cloud', owner: 'devices' });
  const row = page.locator('li.agent').filter({ hasText: 'DSH · web' });
  await row.getByText('DSH · web').click({ button: 'right' });
  const copy = page.getByRole('menuitem', { name: 'Copy Agent ID' });
  await expect(copy).toBeVisible();
  await expect(page.getByRole('menuitem', { name: 'Forget Agent…' })).toHaveAttribute(
    'aria-disabled',
    'true'
  );
  await copy.click();
  assert.ok(await page.evaluate(() => navigator.clipboard.readText()));
});

test('Agent row toggles inline details without interfering with sharing switch', async (t) => {
  const page = await windowTest(t, { scenario: 'cloud', owner: 'devices' });
  const row = page.locator('li.agent').filter({ hasText: 'DSH · web' });
  const disclosure = row.locator('button.agent-disclosure');
  const toggle = row.getByRole('switch', { name: 'Remote control for DSH · web' });

  await expect(disclosure).toHaveAttribute('aria-expanded', 'false');
  await expect(row.locator('.agent-details')).toHaveCount(0);

  await disclosure.click();
  await expect(disclosure).toHaveAttribute('aria-expanded', 'true');
  await waitForCall(page, 'owner_agent_incarnation', { agentId: 'dsh_3080' });

  const details = row.locator('.agent-details');
  await expect(details).toBeVisible();
  await expect(details).toContainText('dsh_3080');
  await expect(details).toContainText('Local socket');
  await expect(details).toContainText('Sessions · Approvals · Live watch');
  await expect(details).toContainText('Incarnation incarnat');
  assert.equal(await page.evaluate(() => document.documentElement.scrollWidth), 520);

  await row.getByRole('button', { name: 'Copy Agent ID for DSH · web' }).click();
  assert.equal(await page.evaluate(() => navigator.clipboard.readText()), 'dsh_3080');
  await expect(disclosure).toHaveAttribute('aria-expanded', 'true');
  await expect(toggle).toBeChecked();

  await toggle.click();
  await waitForCall(page, 'set_source_remote_enabled', { id: 'dsh_3080', enabled: false });
  await expect(disclosure).toHaveAttribute('aria-expanded', 'true');

  await disclosure.click();
  await expect(disclosure).toHaveAttribute('aria-expanded', 'false');
  await expect(row.locator('.agent-details')).toHaveCount(0);
});

test('Hub controls fit a 320px window with keyboard navigation', async (t) => {
  const page = await windowTest(t, { colorScheme: 'dark', scenario: 'signed-out' });
  await page.setViewportSize({ width: 320, height: 544 });
  await expect(button(page, 'Sign in with browser')).toBeVisible();
  await page.keyboard.press('Tab');
  await expect(button(page, 'Sign in with browser')).toBeFocused();
  assert.equal(await page.evaluate(() => document.documentElement.scrollWidth), 320);
  await expect(button(page, 'Advanced')).toBeVisible();
});

test('Agent sharing rolls back a failed toggle and restores keyboard focus', async (t) => {
  const page = await windowTest(t, { owner: 'devices', scenario: 'cloud' });
  const row = page.locator('li.agent').filter({ hasText: 'DSH · web' });
  const toggle = row.getByRole('switch');
  await expect(toggle).toBeChecked();
  await toggle.focus();
  await page.evaluate(() => window.__whaleReinHubMock.setNetwork('error'));
  await page.keyboard.press('Space');
  await waitForCall(page, 'set_source_remote_enabled', { id: 'dsh_3080', enabled: false });
  await expect(row.getByRole('alert')).toContainText('[redacted credential]');
  await expect(toggle).toBeChecked();
  await expect(toggle).toBeFocused();
  await expect(row).not.toContainText(/\/Users\/|token=|abc123/);
});

test('Agent sharing preserves keyboard focus when discovery identity becomes a public Agent ID', async (t) => {
  const page = await windowTest(t, { scenario: 'discovered' });
  const toggle = page.getByRole('switch', { name: 'Remote control for Codex · Restored Mac' });
  await expect(toggle).not.toBeChecked();
  await toggle.focus();
  await page.keyboard.press('Space');
  await waitForCall(page, 'set_source_remote_enabled', {
    id: 'registration_codex_restored',
    enabled: true
  });
  await expect(page.locator('li.agent[data-agent-id="codex_restored"]')).toBeVisible();
  await expect(toggle).toBeChecked();
  await expect(toggle).toBeFocused();
});

for (const [client, action] of [
  ['desktop', 'Restart Codex Desktop'],
  ['cli', 'Open Codex CLI']
]) {
  test(`Codex ${client} action confirms before restarting or sharing`, async (t) => {
    const page = await windowTest(t, { scenario: 'codex-setup' });
    await button(page, 'Connect Codex').click();
    await page.evaluate(() => window.__whaleReinHubMock.setNativeConfirmation(false));
    await button(page, action).click();
    await expect.poll(async () => (await calls(page, 'confirm_native')).length).toEqual(1);
    assert.equal((await calls(page, 'restart_codex_client')).length, 0);
    await page.evaluate(() => window.__whaleReinHubMock.setNativeConfirmation(true));
    await button(page, action).click();
    await waitForCall(page, 'restart_codex_client', { id: 'codex-local', client });
    await expect(
      page.getByRole('switch', { name: 'Share sessions for Codex · Local' })
    ).toBeChecked();
  });
}

test('Closing Codex setup does not launch or share when a socket appears later', async (t) => {
  const page = await windowTest(t, { scenario: 'codex-setup' });
  await button(page, 'Connect Codex').click();
  await button(page, 'Close setup').click();
  await page.evaluate(() => window.__whaleReinHubMock.setCodexSocketReady());
  await expect(page.getByText('Available', { exact: true })).toBeVisible();
  assert.equal((await calls(page, 'restart_codex_client')).length, 0);
  await expect(page.getByRole('switch', { name: 'Share sessions for Codex · Local' })).toHaveCount(
    0
  );
  await button(page, 'Connect Codex').click();
  await expect(
    page.getByRole('switch', { name: 'Share sessions for Codex · Local' })
  ).toBeChecked();
});

test('Diagnostics redact raw secrets and endpoints and stay inside Advanced', async (t) => {
  const page = await windowTest(t, { scenario: 'errors' });
  await expect(button(page, 'Sign in with browser')).toBeVisible();
  await expect(page.locator('main')).not.toContainText('store_write_failed');
  await button(page, 'Advanced').click();
  await page.getByText(/Recent errors \(\d+\)/, { exact: true }).click();
  await expect(page.getByText('store_write_failed')).toBeVisible();
  await expect(page.getByRole('region', { name: 'Diagnostics' })).toContainText(
    '[redacted credential]'
  );
  const html = await page.locator('main').innerHTML();
  assert.doesNotMatch(html, /abc123|\/Users\/|token=|Bearer\s+[A-Za-z0-9_-]+|https?:\/\//i);
});

test('Disconnect closes the live connection and keeps the device paired', async (t) => {
  const page = await windowTest(t, { owner: 'devices', scenario: 'standalone' });
  await expect(page.getByText('iOS · 2 active watches')).toBeVisible();
  await button(page, 'Disconnect Work phone').click();
  await waitForCall(page, 'disconnect_device', { deviceId: 'phone-1' });
  const phone = page
    .getByRole('region', { name: 'Devices' })
    .getByRole('listitem')
    .filter({ hasText: 'Work phone' });
  await expect(phone).toContainText('iOS · Offline');
  await expect(phone.getByRole('button', { name: 'Revoke access for Work phone' })).toBeVisible();
  await expect(button(page, 'Disconnect Studio tablet')).toBeVisible();
});

test('Pairing exposes verified FINISH for local owner approval', async (t) => {
  const page = await windowTest(t, { route: '/pairing', scenario: 'standalone' });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  await expect(button(page, 'Approve')).toHaveCount(0);
  await page.evaluate(() => window.__whaleReinHubMock.finishPairingClaim());
  const request = page.getByRole('region', { name: 'Pairing request from New phone' });
  await expect(request).toContainText('Device-reported name');
  await expect(request).toContainText('AABBCCDDEEFF0011');
  await request.getByRole('button', { name: 'Approve', exact: true }).click();
  await waitForCall(page, 'decide_pairing', { claimId: 'claim-1', approve: true });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'paired');
});
