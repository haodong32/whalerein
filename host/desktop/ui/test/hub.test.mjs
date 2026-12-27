import assert from 'node:assert/strict';
import { readFile, readdir } from 'node:fs/promises';
import { join } from 'node:path';
import { after, before, test } from 'node:test';
import { expect } from '@playwright/test';
import { encode as encodeQr } from 'uqr';
import { openPage, startHarness } from './harness.mjs';

let harness;

// A structurally valid Access invitation longer than 512 characters: a 200-byte
// routing Host id whose punctuation is percent-encoded, a 43-byte token and an
// explicit expiry. Core accepts URIs up to 8192 bytes, so nothing here may be
// truncated before it reaches the QR encoder or the copyable invitation.
const LONG_PAIRING_INVITATION =
  'whalerein://pair?v=1&access=https%3A%2F%2Faccess.example.test&host=' +
  'a%3F'.repeat(100) +
  '&token=' +
  'A'.repeat(43) +
  '&exp=4102444800';

before(async () => {
  harness = await startHarness();
});

after(async () => {
  await harness?.close();
});

async function fixturePage(t, options) {
  const { context, page } = await openPage(harness.browser, options);
  t.after(async () => {
    try {
      await harness.coverage?.collect(page);
    } finally {
      await context.close();
    }
  });
  return page;
}

async function windowTest(
  t,
  { route = '/settings', colorScheme = 'light', owner, scenario, debug, channel, pairing } = {}
) {
  const page = await fixturePage(t, {
    colorScheme,
    viewport: { width: 520, height: 544 },
    permissions: ['clipboard-read', 'clipboard-write']
  });
  const params = new URLSearchParams();
  if (scenario) params.set('scenario', scenario);
  if (owner) params.set('owner', owner);
  if (pairing) params.set('pairing', pairing);
  if (debug) params.set('debug', '1');
  if (channel) params.set('channel', channel);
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

// 32 random bytes, base64url without padding: the only token shape the shared
// enrollment parser accepts. This is a fixture, never a real enrollment code.
const ENROLL_TOKEN = 'A'.repeat(43);
const CA_PEM = '-----BEGIN CERTIFICATE-----\nMIIBszCCARygAwIBAgIU\n-----END CERTIFICATE-----\n';

function enrollCode(access) {
  return `whalerein://enroll?v=1&access=${encodeURIComponent(access)}&token=${ENROLL_TOKEN}`;
}

async function openEnrollDialog(page) {
  await button(page, 'Connect self-hosted server…').click();
  const dialog = page.getByRole('dialog');
  await expect(dialog.getByRole('heading', { name: 'Connect a self-hosted server' })).toBeVisible();
  return dialog;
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

test('Signed-out Cloud pauses Agent sharing until the owner signs in', async (t) => {
  const page = await windowTest(t, { scenario: 'signed-out' });
  const sharing = page.getByRole('switch', { name: 'Remote control for DSH · Default profile' });
  await expect(sharing).toBeVisible();
  await expect(sharing).toBeDisabled();
  await expect(page.getByText('Sign in to change which agents are shared.')).toBeVisible();
  // Signing in re-enables sharing under the Cloud session.
  await page.evaluate(() => window.__whaleReinHubMock.setSignInState('signedIn'));
  await expect(sharing).toBeEnabled();
  await expect(page.getByText('Sign in to change which agents are shared.')).toHaveCount(0);
});

test('Un-enrolled Standalone pauses Agent sharing until a server is connected', async (t) => {
  const page = await windowTest(t, { scenario: 'standalone-unset' });
  await expect(
    page.getByText('Connect a self-hosted server to change which agents are shared.')
  ).toBeVisible();
  // Both unchecked and checked rows stay paused symmetrically until a server is bound.
  const off = page.getByRole('switch', { name: 'Remote control for DSH · Default profile' });
  await expect(off).toBeVisible();
  await expect(off).toBeDisabled();
  const checked = page.getByRole('switch', { name: 'Remote control for Codex · Studio Mac' });
  await expect(checked).toBeChecked();
  await expect(checked).toBeDisabled();
  await expect(page.locator('li.agent').filter({ hasText: 'Codex · Studio Mac' })).toContainText(
    'Paused until server connected'
  );
  // The Cloud sign-in copy must not describe an un-enrolled Standalone Hub.
  await expect(page.getByText('Sign in to change which agents are shared.')).toHaveCount(0);
});

test('Un-enrolled Standalone unlocks Agent sharing after enrollment', async (t) => {
  const page = await windowTest(t, { scenario: 'standalone-unset' });
  const checked = page.getByRole('switch', { name: 'Remote control for Codex · Studio Mac' });
  await expect(checked).toBeChecked();
  await expect(checked).toBeDisabled();

  await button(page, 'Connect server…').click();
  const dialog = page.getByRole('dialog');
  await expect(dialog.getByRole('heading', { name: 'Connect a self-hosted server' })).toBeVisible();
  await page.getByLabel('Host enrollment code').fill(enrollCode('https://access.example.test'));
  await expect(page.getByText(/Server recognized:/)).toBeVisible();
  await button(page, 'Connect and verify').click();
  await waitForCall(page, 'enroll_standalone_server', {
    displayName: 'Studio Mac',
    hasCa: false
  });
  await button(page, 'Done').click();
  await expect(page.getByRole('dialog')).toHaveCount(0);

  // A bound self-hosted server gives sharing a durable authority again.
  await expect(
    page.getByText('Connect a self-hosted server to change which agents are shared.')
  ).toHaveCount(0);
  await expect(checked).toBeEnabled();
  await checked.click();
  await waitForCall(page, 'set_source_remote_enabled', { id: 'codex_studio', enabled: false });
  await expect(checked).not.toBeChecked();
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
  // The production dialog copy is owned by `sign_out_notice` in
  // host/desktop/src/commands/account.rs; the UI mock must surface the same
  // title and message so the window test pins the copy users actually see.
  await waitForCall(page, 'alert_native', {
    title: 'Cloud Host status',
    message:
      'You signed out on this computer. WhaleRein Cloud could not confirm that the Host was disabled.'
  });
});

test('AC-07/14/15/20/24 Advanced switches to Standalone and enrolls instead of a relay', async (t) => {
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
  // The deprecated host:port relay form is gone from Advanced.
  await expect(page.getByLabel('Relay address')).toHaveCount(0);
  await page.evaluate(() => window.__whaleReinHubMock.setNativeConfirmation(false));
  await button(page, 'Switch to Standalone').click();
  assert.equal((await calls(page, 'switch_service_mode')).length, 0);
  await page.evaluate(() => window.__whaleReinHubMock.setNativeConfirmation(true));
  await button(page, 'Switch to Standalone').click();
  await waitForCall(page, 'switch_service_mode', {
    mode: 'standalone',
    cloudEnvironment: 'production'
  });
  // A fresh Standalone profile has no server yet, so enrollment opens in place.
  const dialog = page.getByRole('dialog');
  await expect(dialog.getByRole('heading', { name: 'Connect a self-hosted server' })).toBeVisible();
  await page.getByLabel('Host enrollment code').fill(enrollCode('https://access.example.test'));
  await expect(page.getByText(/Server recognized:/)).toBeVisible();
  await button(page, 'Connect and verify').click();
  await waitForCall(page, 'enroll_standalone_server', {
    displayName: 'Studio Mac',
    hasCa: false
  });
  await expect(page.getByText('Self-hosted server connected', { exact: true })).toBeVisible();
  await button(page, 'Done').click();
  await expect(page.getByRole('dialog')).toHaveCount(0);
  const connection = page.getByRole('region', { name: 'Connection' });
  await expect(connection).toContainText('https://access.example.test');
  await button(page, 'Use Cloud').click();
  await waitForCall(page, 'switch_service_mode', { mode: 'cloud', cloudEnvironment: 'production' });
  await expect(page.getByRole('region', { name: 'Connection' })).toContainText('WhaleRein Cloud');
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

  const preview = await windowTest(t, { channel: 'preview', scenario: 'cloud' });
  await expect(preview.getByText('PREVIEW', { exact: true })).toBeVisible();
  await expect(preview.getByLabel('Cloud environment')).toHaveValue('staging');
});

test('Failed debug environment switch restores the displayed environment', async (t) => {
  const page = await windowTest(t, { debug: true, scenario: 'cloud' });
  const environment = page.getByLabel('Cloud environment');
  await expect(environment).toHaveValue('staging');
  await page.evaluate(() => window.__whaleReinHubMock.setNetwork('error'));
  await environment.selectOption('local');
  await waitForCall(page, 'switch_service_mode', { mode: 'cloud', cloudEnvironment: 'local' });
  // The failed command leaves the service on staging; the select must not keep
  // showing the environment the user attempted to switch to.
  await expect(environment).toHaveValue('staging');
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

test('Standalone Settings shows the enrolled server, devices and pending approvals', async (t) => {
  const configured = await windowTest(t, { scenario: 'standalone', owner: 'devices' });
  await expect(configured.getByRole('heading', { name: 'Self-hosted server' })).toBeVisible();
  await expect(configured.getByText('Studio Mac · https://access.example.test')).toBeVisible();
  await expect(configured.getByText(/Fingerprint/)).toBeVisible();
  const pair = button(configured, 'Pair new device');
  await expect(pair).toBeEnabled();
  await expect(
    configured.getByRole('region', { name: 'Devices' }).getByText('Work phone')
  ).toBeVisible();
  // Pending device approvals reuse the pairing request cards.
  await configured.evaluate(() => window.__whaleReinHubMock.finishPairingClaim());
  const request = configured.getByRole('region', { name: 'Pairing request from New phone' });
  await expect(request).toBeVisible();
  await request.getByRole('button', { name: 'Approve', exact: true }).click();
  await waitForCall(configured, 'decide_pairing', { claimId: 'claim-1', approve: true });
  await expect(request).toHaveCount(0);
  // Pairing opens the dedicated window last: the route changes away from Settings.
  await pair.click();
  await waitForCall(configured, 'open_pairing_window', null);

  const unset = await windowTest(t, { scenario: 'standalone-unset' });
  await expect(unset.getByText('No self-hosted server connected', { exact: true })).toBeVisible();
  await expect(button(unset, 'Pair new device')).toHaveCount(0);
  await button(unset, 'Connect server…').click();
  await expect(unset.getByRole('dialog')).toBeVisible();

  const failed = await windowTest(t, { scenario: 'standalone-error' });
  await expect(failed.getByText('Studio Mac · https://access.example.test')).toBeVisible();
  await expect(
    failed.getByText('The self-hosted server configuration could not be read.')
  ).toBeVisible();
  await expect(button(failed, 'Pair new device')).toBeDisabled();
  await expect(failed.getByText('No devices connected.', { exact: true })).toBeVisible();
});

test('Advanced surfaces the server configuration error in the Connection section', async (t) => {
  const page = await windowTest(t, { route: '/advanced', scenario: 'standalone-error' });
  const connection = page.getByRole('region', { name: 'Connection' });
  await expect(connection).toContainText('https://access.example.test');
  await expect(connection).toContainText('Custom CA certificate imported');
  // The window where the server is edited must explain the same failure that
  // Settings reports.
  await expect(connection.getByRole('alert')).toContainText(
    'The self-hosted server configuration could not be read.'
  );
  await expect(connection.getByRole('button', { name: 'Change server or CA…' })).toBeVisible();
  await expect(page.getByLabel('Relay address')).toHaveCount(0);
});

test('Settings and Advanced explain a Hub startup failure', async (t) => {
  const settings = await windowTest(t, { scenario: 'startup-error' });
  await expect(settings.getByRole('alert')).toContainText(
    'the Hub service could not start: the state directory is unavailable.'
  );
  await expect(settings.getByRole('heading', { name: 'Sign in to WhaleRein' })).toBeVisible();
  await expect(settings.getByText('No local agents found.')).toBeVisible();

  const advanced = await windowTest(t, { route: '/advanced', scenario: 'startup-error' });
  await expect(advanced.getByRole('alert')).toContainText(
    'the Hub service could not start: the state directory is unavailable.'
  );
});

test('Settings explains a lost selection on an unbound Standalone Hub', async (t) => {
  const settings = await windowTest(t, { scenario: 'standalone-unset-error' });
  // The Hub stays Standalone: a lost service.json must not look like the
  // Cloud sign-in screen, and the loss must be explained even though no
  // self-hosted server is bound.
  await expect(settings.getByRole('heading', { name: 'Sign in to WhaleRein' })).toHaveCount(0);
  await expect(
    settings.getByText('No self-hosted server connected', { exact: true })
  ).toBeVisible();
  await expect(
    settings.getByRole('alert').filter({ hasText: 'service settings are missing' })
  ).toContainText('service settings are missing although this Hub has existing state.');
});

test('Settings surfaces initial source and runtime load failures with retry', async (t) => {
  const discovery = await windowTest(t, { scenario: 'discovery-error' });
  // The account/settings shell still loads; only the agents read failed.
  await expect(button(discovery, 'Sign out')).toBeVisible();
  await expect(discovery.getByRole('alert')).toContainText('Agent discovery failed');
  // The runtime snapshot still supplies rows; the error explains that the
  // control/discovery read failed rather than hiding the shell.
  await expect(discovery.locator('li.agent').first()).toBeVisible();
  await discovery.evaluate(() => window.__whaleReinHubMock.setDiscoveryFailure(false));
  await button(discovery, 'Retry').click();
  await expect(discovery.getByRole('alert')).toHaveCount(0);
  await expect(discovery.locator('li.agent').first()).toBeVisible();

  const runtime = await windowTest(t, { scenario: 'runtime-error' });
  await expect(runtime.getByRole('alert')).toContainText('Runtime snapshot unavailable.');
  // Source rows still render from listSources; only the runtime read is missing.
  await expect(runtime.locator('li.agent').first()).toBeVisible();
  await runtime.evaluate(() => window.__whaleReinHubMock.setRuntimeSnapshotFailure(false));
  await button(runtime, 'Retry').click();
  await expect(runtime.getByRole('alert')).toHaveCount(0);
});

test('A runtime read failure does not report the Cloud relay as offline', async (t) => {
  const page = await windowTest(t, { scenario: 'runtime-error' });
  // The account and settings shell loaded; only the canonical runtime snapshot
  // failed. The account line must not invent a relay state it did not observe.
  await expect(button(page, 'Sign out')).toBeVisible();
  await expect(page.getByRole('alert')).toContainText('Runtime snapshot unavailable.');
  await expect(page.getByText('Relay offline', { exact: true })).toHaveCount(0);
  assert.equal((await calls(page, 'runtime_snapshot')).length > 0, true);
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

test('Pairing window asks for a self-hosted server before minting an invitation', async (t) => {
  const page = await windowTest(t, { route: '/pairing', scenario: 'standalone-unset' });
  await expect(page.getByText("Standalone pairing couldn't start", { exact: true })).toBeVisible();
  await expect(page.getByText(/not connected to a self-hosted server/)).toBeVisible();
  await expect(
    page.getByText(/Connect this Hub to a self-hosted server in Settings/)
  ).toBeVisible();
  await expect(page.getByRole('img', { name: 'Pairing QR code' })).toHaveCount(0);
  await expect(button(page, 'Try again')).toBeVisible();
  assert.equal((await calls(page, 'pairing_status')).length, 0);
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

test('Agent rows explain unavailable and non-running states with the model detail', async (t) => {
  const needsRestart = await windowTest(t, { scenario: 'needsRestart' });
  const restartRow = needsRestart.locator('li.agent').filter({ hasText: 'DSH · web · :3080' });
  await expect(restartRow).toContainText('Not available');
  await expect(restartRow).toContainText(
    'Quit and reopen this DSH profile to finish setup. Restarting WhaleRein Hub is not enough.'
  );

  const unsupported = await windowTest(t, { scenario: 'unsupported' });
  const unsupportedRow = unsupported
    .locator('li.agent')
    .filter({ hasText: 'Preview agent · unsupported build' });
  await expect(unsupportedRow).toContainText('Not available');
  await expect(unsupportedRow).toContainText('This agent type is not supported yet.');

  const notRunning = await windowTest(t, { scenario: 'notRunning' });
  const runningRow = notRunning.locator('li.agent').filter({ hasText: 'Codex · Office CLI' });
  await expect(runningRow).toContainText('Not running');
  await expect(runningRow).toContainText('Start this agent first.');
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

test('Closing Codex setup while a connect is in flight does not reopen it', async (t) => {
  const page = await windowTest(t, { scenario: 'codex-setup' });
  await button(page, 'Connect Codex').click();
  await expect(page.getByText('Open Codex with the shared App Server.')).toBeVisible();
  await page.evaluate(() => window.__whaleReinHubMock.holdNextCodexConnect());
  await button(page, 'Connect Codex').click();
  await expect.poll(async () => (await calls(page, 'connect_codex')).length).toBe(2);
  await button(page, 'Close setup').click();
  await expect(page.getByText('Open Codex with the shared App Server.')).toHaveCount(0);
  await page.evaluate(() => window.__whaleReinHubMock.releaseCodexConnect());
  // The response settles after the click; a disabled Connect Codex means the
  // in-flight command has finished handling.
  await expect(button(page, 'Connect Codex')).toBeEnabled();
  await expect(page.getByText('Open Codex with the shared App Server.')).toHaveCount(0);
  await expect(page.getByRole('button', { name: 'Copy Codex CLI command' })).toHaveCount(0);
});

test('Closing Codex setup during a restart does not leave a waiting session', async (t) => {
  const page = await windowTest(t, { scenario: 'codex-setup' });
  await button(page, 'Connect Codex').click();
  await expect(page.getByText('Open Codex with the shared App Server.')).toBeVisible();
  await page.evaluate(() => window.__whaleReinHubMock.holdNextCodexRestart());
  await button(page, 'Restart Codex Desktop').click();
  await expect.poll(async () => (await calls(page, 'restart_codex_client')).length).toBe(1);
  await button(page, 'Close setup').click();
  await expect(page.getByText('Open Codex with the shared App Server.')).toHaveCount(0);
  await page.evaluate(() => window.__whaleReinHubMock.releaseCodexRestart());
  // The restart finishes after setup was closed. Reopening setup while the
  // socket is not yet discoverable must show instructions, not a waiting state
  // inherited from the closed restart, and must not auto-connect when the
  // socket later appears.
  await expect(button(page, 'Connect Codex')).toBeEnabled();
  await page.evaluate(() => window.__whaleReinHubMock.setCodexSocketReady(false));
  await button(page, 'Connect Codex').click();
  await expect(page.getByText('Open Codex with the shared App Server.')).toBeVisible();
  await expect(page.getByText('Waiting for Codex App Server…')).toHaveCount(0);
  const connects = (await calls(page, 'connect_codex')).length;
  await page.evaluate(() => window.__whaleReinHubMock.setCodexSocketReady());
  await expect(page.getByText('Available', { exact: true })).toBeVisible({ timeout: 5000 });
  await page.waitForTimeout(300);
  assert.equal((await calls(page, 'connect_codex')).length, connects);
  await expect(page.getByRole('switch', { name: 'Share sessions for Codex · Local' })).toHaveCount(
    0
  );
});

test('Retrying a failed DSH App Server repair clears the previous error', async (t) => {
  const page = await windowTest(t, { scenario: 'dsh-app-server-conflict' });
  const row = page.locator('li.agent').filter({ hasText: 'DSH · Work' });
  const repair = row.getByRole('button', { name: 'Repair DSH App Server for DSH · Work' });
  await expect(repair).toBeVisible();
  await page.evaluate(() => window.__whaleReinHubMock.setNetwork('error'));
  await repair.click();
  await expect(row.getByRole('alert')).toContainText('could not reach its local service');
  // The local service recovers and the owner retries the same profile.
  await page.evaluate(() => window.__whaleReinHubMock.setNetwork('ok'));
  await expect(repair).toBeEnabled();
  await repair.click();
  await waitForCall(page, 'apply_dsh_app_server', { id: 'dsh-plugin-conflict' });
  await expect(row).toContainText('Restart this DSH profile');
  await expect(row.getByRole('alert')).toHaveCount(0);
});

test('DSH App Server conflict copy stays grammatical and keeps the Plugin conflict state', async (t) => {
  const page = await windowTest(t, { scenario: 'dsh-app-server-conflict' });
  const row = page.locator('li.agent').filter({ hasText: 'DSH · Work' });
  await expect(row).toContainText('Plugin conflict');
  await expect(row).toContainText(
    'Both DSH support packages are set up. Repair this profile and restart DSH.'
  );
  await expect(row).not.toContainText('Both DSH support are installed');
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

test('Diagnostic projections redact authorization headers and token fields', async (t) => {
  const page = await fixturePage(t);
  await page.route('**/redaction-contract', (route) =>
    route.fulfill({ contentType: 'text/html', body: '' })
  );
  await page.goto(harness.baseURL + '/redaction-contract');
  const result = await page.evaluate(async (moduleUrl) => {
    window.__TAURI_INTERNALS__ = {
      transformCallback() {
        return 1;
      },
      async invoke() {
        return {};
      }
    };
    const { safeText } = await import(moduleUrl);
    return {
      basic: safeText('Authorization: Basic dXNlcjpwYXNz'),
      proxy: safeText('Proxy-Authorization: Basic dXNlcjpwYXNz'),
      tokenFields: safeText('access_token=abc123 refreshToken=def456'),
      json: safeText('{"client_secret":"topsecret","access-token":"ghi789"}'),
      cookie: safeText('Cookie: session=xyz; other=1'),
      visible: safeText('token_count=3 monkey=banana sort_key=name')
    };
  }, '/' + harness.bridgeModule);
  for (const [name, value] of Object.entries(result)) {
    if (name === 'visible') continue;
    assert.doesNotMatch(
      value,
      /dXNlcjpwYXNz|abc123|def456|topsecret|ghi789|session=xyz/,
      `${name} leaked a credential: ${value}`
    );
  }
  assert.equal(result.visible, 'token_count=3 monkey=banana sort_key=name');
});

test('Text projections count Unicode characters, not UTF-16 code units', async (t) => {
  const page = await fixturePage(t);
  await page.route('**/unicode-contract', (route) =>
    route.fulfill({ contentType: 'text/html', body: '' })
  );
  await page.goto(harness.baseURL + '/unicode-contract');
  const result = await page.evaluate(async (moduleUrl) => {
    window.__TAURI_INTERNALS__ = {
      transformCallback() {
        return 1;
      },
      async invoke() {
        return {};
      }
    };
    const { safeText } = await import(moduleUrl);
    return {
      exact: safeText('😀'.repeat(120)),
      capped: safeText('😀'.repeat(130)),
      keptAscii: safeText('a'.repeat(120)),
      mixed: safeText('a'.repeat(119) + '😀😀', 120)
    };
  }, '/' + harness.bridgeModule);
  assert.equal(result.exact, '😀'.repeat(120));
  assert.equal(result.capped, '😀'.repeat(120));
  assert.equal(result.keptAscii, 'a'.repeat(120));
  // Truncation stops on a character boundary instead of splitting a surrogate pair.
  assert.equal(result.mixed, 'a'.repeat(119) + '😀');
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

test('Pairing window observes approval and commit from the tray or Settings', async (t) => {
  const page = await windowTest(t, { route: '/pairing', scenario: 'standalone' });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  await page.evaluate(() => window.__whaleReinHubMock.finishPairingClaim());
  await expect(page.getByRole('region', { name: 'Pairing request from New phone' })).toBeVisible();
  // Tray "Pair <name> > Approve…" or Settings approve; the backend records the
  // terminal paired outcome and the window reads it from pairing_status.
  await page.evaluate(() => window.__whaleReinHubMock.decidePairingElsewhere(true));
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'paired', { timeout: 4000 });
  // The detail comes from the backend status projection, not from diffing the
  // owner snapshot's paired-device list.
  await expect(page.getByText('The Host activated access for New phone.')).toBeVisible();
  await expect(page.getByText('Device approved', { exact: true })).toBeVisible();
});

test('Pairing window stays waiting when another surface rejects the claim', async (t) => {
  const page = await windowTest(t, { route: '/pairing', scenario: 'standalone' });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  await page.evaluate(() => window.__whaleReinHubMock.finishPairingClaim());
  await expect(page.getByRole('region', { name: 'Pairing request from New phone' })).toBeVisible();
  await page.evaluate(() => window.__whaleReinHubMock.decidePairingElsewhere(false));
  await expect(page.getByRole('region', { name: 'Pairing request from New phone' })).toHaveCount(0);
  await page.waitForTimeout(1400);
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  await expect(page.getByText('Device approved', { exact: true })).toHaveCount(0);
});

test('Pairing window reports a terminal approval the backend records after expiry', async (t) => {
  const page = await windowTest(t, { route: '/pairing', scenario: 'standalone' });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  await page.evaluate(() =>
    window.__whaleReinHubMock.setPairingState(
      'expired',
      'The invitation expired; create a new one.'
    )
  );
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'expired', { timeout: 4000 });
  // A committed approval is terminal and outlives the invitation deadline, so
  // the backend can report paired after the window has already shown expired.
  await page.evaluate(() =>
    window.__whaleReinHubMock.setPairingState('paired', 'The Host activated access for New phone.')
  );
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'paired', { timeout: 2000 });
  await expect(page.getByText('The Host activated access for New phone.')).toBeVisible();
});

test('Pairing window applies a terminal event that arrives during an in-flight status read', async (t) => {
  const page = await windowTest(t, { route: '/pairing', scenario: 'standalone' });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  await page.evaluate(() =>
    window.__whaleReinHubMock.setPairingState(
      'expired',
      'The invitation expired; create a new one.'
    )
  );
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'expired', { timeout: 4000 });
  // A non-terminal owner event starts a slow pairing_status read.
  await page.evaluate(() => window.__whaleReinHubMock.holdNextPairingStatus());
  const before = (await calls(page, 'pairing_status')).length;
  await page.evaluate(() => window.__whaleReinHubMock.finishPairingClaim());
  await expect.poll(async () => (await calls(page, 'pairing_status')).length).toBe(before + 1);
  // The approval commits while that read still carries the stale expired state.
  await page.evaluate(() => window.__whaleReinHubMock.decidePairingElsewhere(true));
  await page.evaluate(() => window.__whaleReinHubMock.releasePairingStatus());
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'paired', { timeout: 1500 });
  await expect(page.getByText('The Host activated access for New phone.')).toBeVisible();
  // The stale in-flight read carried `expired`; observing `paired` required the
  // queued re-read.
  assert.ok((await calls(page, 'pairing_status')).length > before + 1);
});

test('Pairing window keeps a new invitation when a stale status read reports expired', async (t) => {
  const page = await windowTest(t, { route: '/pairing', pairing: 'expired' });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'expired');
  // An owner event on the expired invitation starts a status read carrying the
  // old expired state. Hold it open while the user replaces the invitation.
  await page.evaluate(() => window.__whaleReinHubMock.holdNextPairingStatus());
  const before = (await calls(page, 'pairing_status')).length;
  await page.evaluate(() => window.__whaleReinHubMock.finishPairingClaim());
  await expect.poll(async () => (await calls(page, 'pairing_status')).length).toBe(before + 1);
  await button(page, 'Create a new invitation').click();
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  await expect(page.getByRole('img', { name: 'Pairing QR code' })).toBeVisible();
  // The replaced invitation's response must not hide the new invitation.
  await page.evaluate(() => window.__whaleReinHubMock.releasePairingStatus());
  await page.waitForTimeout(200);
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  await expect(page.getByRole('img', { name: 'Pairing QR code' })).toBeVisible();
  await expect(page.getByText('Invitation expired', { exact: true })).toHaveCount(0);
});

test('Pairing window ignores a replaced status read instead of refreshing owner requests', async (t) => {
  const page = await windowTest(t, { route: '/pairing', scenario: 'loading', pairing: 'expired' });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'expired');
  assert.equal((await calls(page, 'owner_snapshot')).length, 0);
  // Hold a status read while the backend already reports waiting; the window
  // still shows the expired invitation that the user is about to replace.
  await page.evaluate(() => window.__whaleReinHubMock.holdNextPairingStatus());
  const statusBefore = (await calls(page, 'pairing_status')).length;
  await page.evaluate(() => window.__whaleReinHubMock.setPairingState('waiting'));
  await expect
    .poll(async () => (await calls(page, 'pairing_status')).length)
    .toBe(statusBefore + 1);
  await button(page, 'Create a new invitation').click();
  const refreshed = (await calls(page, 'owner_snapshot')).length;
  // Release the replaced invitation's waiting response while the new
  // invitation is still being minted; it must not refresh the request list.
  await page.evaluate(() => window.__whaleReinHubMock.releasePairingStatus());
  await page.waitForTimeout(150);
  assert.equal((await calls(page, 'owner_snapshot')).length, refreshed);
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting', { timeout: 4000 });
  await expect(page.getByRole('img', { name: 'Pairing QR code' })).toBeVisible();
});

test('Pairing window clears a local invitation when the Hub reports it idle', async (t) => {
  const page = await windowTest(t, { route: '/pairing', scenario: 'standalone' });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  await expect(page.getByRole('img', { name: 'Pairing QR code' })).toBeVisible();
  // A mode switch, sign-in/sign-out or relay change clears the Hub's pending
  // pairing while this window remains open.
  await page.evaluate(() => window.__whaleReinHubMock.setPairingState('idle'));
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'idle', { timeout: 4000 });
  await expect(page.getByRole('img', { name: 'Pairing QR code' })).toHaveCount(0);
  await expect(
    page.getByText('Waiting for a device to approve this invitation. Keep this window open.')
  ).toHaveCount(0);
  await expect(page.getByText('No active invitation', { exact: true })).toBeVisible();
  await expect(page.getByText(/This invitation was cleared after the Hub account/)).toBeVisible();
  // Polling stops once the invitation is invalidated.
  await page.waitForTimeout(200);
  const before = (await calls(page, 'pairing_status')).length;
  await page.waitForTimeout(2200);
  assert.equal((await calls(page, 'pairing_status')).length, before);
});

test('Pairing window resumes polling when an expired invitation becomes waiting', async (t) => {
  const page = await windowTest(t, { route: '/pairing', pairing: 'expired' });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'expired');
  // The Hub reports a live invitation for this window after its first
  // invitation expired; the QR code returns and polling must resume.
  await page.evaluate(() => window.__whaleReinHubMock.setPairingState('waiting'));
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting', { timeout: 4000 });
  await expect(page.getByRole('img', { name: 'Pairing QR code' })).toBeVisible();
  const before = (await calls(page, 'pairing_status')).length;
  await expect
    .poll(async () => (await calls(page, 'pairing_status')).length, { timeout: 3000 })
    .toBeGreaterThan(before);
});

test('Pairing window does not restart polling when a terminal event ends begin() during the request refresh', async (t) => {
  const page = await windowTest(t, { route: '/pairing', pairing: 'expired' });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'expired');
  assert.equal((await calls(page, 'owner_snapshot')).length, 0);
  await page.evaluate(() => window.__whaleReinHubMock.holdNextOwnerSnapshot());
  await button(page, 'Create a new invitation').click();
  await expect.poll(async () => (await calls(page, 'owner_snapshot')).length).toBe(1);
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  // The approval commits while begin() is still awaiting its request refresh.
  await page.evaluate(() =>
    window.__whaleReinHubMock.setPairingState('paired', 'The Host activated access for New phone.')
  );
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'paired', { timeout: 4000 });
  await page.waitForTimeout(200);
  const statusAtPaired = (await calls(page, 'pairing_status')).length;
  await page.evaluate(() => window.__whaleReinHubMock.releaseOwnerSnapshot());
  await page.waitForTimeout(1400);
  // Starting the timer after the refresh would keep polling a terminal window.
  assert.equal((await calls(page, 'pairing_status')).length, statusAtPaired);
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'paired');
});

test('Pairing window keeps a terminal paired result when the request refresh fails', async (t) => {
  const page = await windowTest(t, { route: '/pairing', pairing: 'expired' });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'expired');
  assert.equal((await calls(page, 'owner_snapshot')).length, 0);
  await page.evaluate(() => window.__whaleReinHubMock.holdNextOwnerSnapshot());
  await button(page, 'Create a new invitation').click();
  await expect.poll(async () => (await calls(page, 'owner_snapshot')).length).toBe(1);
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  // The approval commits while begin() is still awaiting the request refresh.
  await page.evaluate(() =>
    window.__whaleReinHubMock.setPairingState('paired', 'The Host activated access for New phone.')
  );
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'paired', { timeout: 4000 });
  await expect(page.getByText('The Host activated access for New phone.')).toBeVisible();
  // The request-list refresh now fails after the terminal outcome is visible.
  await page.evaluate(() => window.__whaleReinHubMock.setNetwork('error'));
  await page.evaluate(() => window.__whaleReinHubMock.releaseOwnerSnapshot());
  await page.waitForTimeout(300);
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'paired');
  await expect(page.getByText('Device approved', { exact: true })).toBeVisible();
  await expect(page.getByText('Pairing stopped', { exact: true })).toHaveCount(0);
});

test('Pairing window keeps the newest owner requests when a begin() refresh finishes after a poll', async (t) => {
  const page = await windowTest(t, { route: '/pairing', pairing: 'expired' });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'expired');
  assert.equal((await calls(page, 'owner_snapshot')).length, 0);
  // The new invitation's begin() request-list read is slow and captured before
  // the device confirmed FINISH.
  await page.evaluate(() => window.__whaleReinHubMock.holdNextOwnerSnapshot());
  await button(page, 'Create a new invitation').click();
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  await expect.poll(async () => (await calls(page, 'owner_snapshot')).length).toBe(1);
  // The state event starts a poll whose newer snapshot contains the claim.
  await page.evaluate(() => window.__whaleReinHubMock.finishPairingClaim());
  const request = page.getByRole('region', { name: 'Pairing request from New phone' });
  await expect(request).toBeVisible();
  // The older begin() snapshot now returns with its empty request list; it must
  // not replace the newer snapshot and hide the request even briefly before the
  // next poll restores it.
  const removed = await page.evaluate(async () => {
    const target = document.querySelector('section[aria-label="Pairing request from New phone"]');
    let removed = false;
    const observer = new MutationObserver(() => {
      if (!target?.isConnected) removed = true;
    });
    observer.observe(document.querySelector('main'), { childList: true, subtree: true });
    window.__whaleReinHubMock.releaseOwnerSnapshot();
    await new Promise((resolve) => setTimeout(resolve, 250));
    observer.disconnect();
    return removed;
  });
  assert.equal(removed, false, 'an older snapshot must not hide the newer request list');
  await expect(request).toBeVisible();
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
});

test('Pairing window keeps the newer owner requests when an older begin() refresh fails', async (t) => {
  const page = await windowTest(t, { route: '/pairing', pairing: 'expired' });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'expired');
  assert.equal((await calls(page, 'owner_snapshot')).length, 0);
  // The new invitation's begin() request-list read is slow, captured the empty
  // owner view, and will fail after the poll below has already read the claim.
  await page.evaluate(() => window.__whaleReinHubMock.holdNextOwnerSnapshot(true));
  await button(page, 'Create a new invitation').click();
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  await expect.poll(async () => (await calls(page, 'owner_snapshot')).length).toBe(1);
  await page.evaluate(() => window.__whaleReinHubMock.finishPairingClaim());
  const request = page.getByRole('region', { name: 'Pairing request from New phone' });
  await expect(request).toBeVisible();
  // The older begin() refresh now rejects; the newer poll result must stand and
  // the window must not turn into an error.
  await page.evaluate(() => window.__whaleReinHubMock.releaseOwnerSnapshot());
  await page.waitForTimeout(200);
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  await expect(request).toBeVisible();
  await expect(page.getByText('Pairing stopped', { exact: true })).toHaveCount(0);
});

test('Pairing window honors a queued re-read when the request refresh fails', async (t) => {
  const page = await windowTest(t, { route: '/pairing', scenario: 'standalone' });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  await expect.poll(async () => (await calls(page, 'owner_snapshot')).length).toBe(1);
  // A claim event starts a poll whose request refresh is held open.
  await page.evaluate(() => window.__whaleReinHubMock.holdNextOwnerSnapshot(true));
  await page.evaluate(() => window.__whaleReinHubMock.finishPairingClaim());
  await expect.poll(async () => (await calls(page, 'owner_snapshot')).length).toBe(2);
  const statusBefore = (await calls(page, 'pairing_status')).length;
  // Approval commits from another surface while that refresh is still open,
  // queuing a re-read. The open refresh then fails; the queued re-read must
  // still observe the terminal outcome instead of the window reporting an error.
  await page.evaluate(() => window.__whaleReinHubMock.decidePairingElsewhere(true));
  await page.evaluate(() => window.__whaleReinHubMock.releaseOwnerSnapshot());
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'paired', { timeout: 2000 });
  await expect(page.getByText('The Host activated access for New phone.')).toBeVisible();
  await expect(page.getByText('Pairing stopped', { exact: true })).toHaveCount(0);
  assert.ok((await calls(page, 'pairing_status')).length > statusBefore);
});

test('Pairing window keeps a terminal paired outcome when a queued status re-read fails', async (t) => {
  const page = await windowTest(t, { route: '/pairing', scenario: 'standalone' });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  // The next status read starts and captures the committed paired outcome, then
  // hangs while the state event below queues a re-read.
  await page.evaluate(() => window.__whaleReinHubMock.holdNextPairingStatus());
  const statusBefore = (await calls(page, 'pairing_status')).length;
  await page.evaluate(() =>
    window.__whaleReinHubMock.setPairingState('paired', 'The Host activated access for New phone.')
  );
  await expect
    .poll(async () => (await calls(page, 'pairing_status')).length)
    .toBe(statusBefore + 1);
  // A claim event (as `decide_pairing` emits) queues a re-read while that read
  // is still open, and the connection fails before the re-read can run.
  await page.evaluate(() => window.__whaleReinHubMock.finishPairingClaim());
  await page.evaluate(() => window.__whaleReinHubMock.setNetwork('error'));
  await page.evaluate(() => window.__whaleReinHubMock.releasePairingStatus());
  // The terminal outcome already observed owns the window; a queued re-read
  // must not start or replace it with an error.
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'paired', { timeout: 1500 });
  await expect(page.getByText('Device approved', { exact: true })).toBeVisible();
  await expect(page.getByText('Pairing stopped', { exact: true })).toHaveCount(0);
  await page.waitForTimeout(200);
  assert.equal(
    (await calls(page, 'pairing_status')).length,
    statusBefore + 1,
    'a terminal paired outcome must not start another status read'
  );
});

test('Pairing window polls a new invitation while an earlier status read is still pending', async (t) => {
  const page = await windowTest(t, { route: '/pairing', pairing: 'expired' });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'expired');
  await page.evaluate(() => window.__whaleReinHubMock.holdNextPairingStatus());
  const statusBefore = (await calls(page, 'pairing_status')).length;
  await page.evaluate(() => window.__whaleReinHubMock.finishPairingClaim());
  await expect
    .poll(async () => (await calls(page, 'pairing_status')).length)
    .toBe(statusBefore + 1);
  // Replace the invitation while the earlier generation's status read hangs.
  await button(page, 'Create a new invitation').click();
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting', { timeout: 4000 });
  await expect(page.getByRole('img', { name: 'Pairing QR code' })).toBeVisible();
  const afterBegin = (await calls(page, 'pairing_status')).length;
  await expect
    .poll(async () => (await calls(page, 'pairing_status')).length, { timeout: 3000 })
    .toBeGreaterThan(afterBegin);
  // A later terminal event is still observed while the earlier read hangs.
  await page.evaluate(() =>
    window.__whaleReinHubMock.setPairingState('paired', 'The Host activated access for New phone.')
  );
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'paired', { timeout: 4000 });
  // Releasing the earlier generation's stale response must not hide it.
  await page.evaluate(() => window.__whaleReinHubMock.releasePairingStatus());
  await page.waitForTimeout(200);
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'paired');
});

test('Pairing window skips the owner request read when begin() reports a non-waiting outcome', async (t) => {
  for (const outcome of ['paired', 'idle', 'error', 'expired']) {
    const page = await windowTest(t, { route: '/pairing', pairing: outcome });
    await expect(page.locator('main')).toHaveAttribute('data-phase', outcome, { timeout: 4000 });
    // Only `waiting` owns the live owner request list; `paired`, `idle`,
    // `error` and `expired` must not fetch owner requests from begin().
    await page.waitForTimeout(300);
    assert.equal(
      (await calls(page, 'owner_snapshot')).length,
      0,
      `begin() must not read owner requests for ${outcome}`
    );
  }
});

test('Pairing window does not start polling when closing an expired invitation fails', async (t) => {
  const page = await windowTest(t, { route: '/pairing', pairing: 'expired' });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'expired');
  const statusBefore = (await calls(page, 'pairing_status')).length;
  await page.evaluate(() => window.__whaleReinHubMock.holdNextWindowClose(true));
  await button(page, 'Close window').click();
  await waitForCall(page, 'close_window', { label: 'pairing' });
  await page.evaluate(() => window.__whaleReinHubMock.releaseWindowClose());
  await expect(page.getByText('The window could not close', { exact: true })).toBeVisible();
  await page.waitForTimeout(1400);
  assert.equal(
    (await calls(page, 'pairing_status')).length,
    statusBefore,
    'a failed close on an expired invitation must not start the 1s polling timer'
  );
  // A subsequent close attempt still works because closing was reset.
  await button(page, 'Close window').click();
  await expect(page.getByText('This window is closed')).toBeVisible();
});

test('Pairing window clears the cancelled invitation when confirmCancel() fails to close the window', async (t) => {
  const page = await windowTest(t, { route: '/pairing', scenario: 'standalone' });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  await page.evaluate(() => {
    window.__whaleReinHubMock.setNativeConfirmation(true);
    window.__whaleReinHubMock.holdNextWindowClose(true);
  });
  await button(page, 'Cancel pairing').click();
  await waitForCall(page, 'cancel_standalone_pairing', null);
  await waitForCall(page, 'close_window', { label: 'pairing' });
  await page.evaluate(() => window.__whaleReinHubMock.releaseWindowClose());
  await expect(page.getByText('The window could not close.')).toBeVisible();
  // The cancel committed on the Hub, so the window must not keep presenting the
  // cancelled invitation (or its QR) as live while the native close failed.
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'idle');
  await expect(page.getByRole('img', { name: 'Pairing QR code' })).toHaveCount(0);
  await expect(
    page.getByText('This invitation was cancelled. Create a new one to pair a device.')
  ).toBeVisible();
  await expect(
    page.getByText('Waiting for a device to approve this invitation. Keep this window open.')
  ).toHaveCount(0);
  await expect(button(page, 'Cancel pairing')).toHaveCount(0);
  // Because `closing` was reset on failure, closing the window manually still works.
  await button(page, 'Close window').click();
  await expect(page.getByText('This window is closed')).toBeVisible();
});

test('Pairing window keeps the live invitation polling when cancelling the invitation fails', async (t) => {
  const page = await windowTest(t, { route: '/pairing', scenario: 'standalone' });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  await expect(page.getByRole('img', { name: 'Pairing QR code' })).toBeVisible();
  await page.evaluate(() => {
    window.__whaleReinHubMock.setNativeConfirmation(true);
    window.__whaleReinHubMock.failNextPairingCancel();
  });
  const statusBefore = (await calls(page, 'pairing_status')).length;
  const ownerBefore = (await calls(page, 'owner_snapshot')).length;
  await button(page, 'Cancel pairing').click();
  await waitForCall(page, 'cancel_standalone_pairing', null);
  await expect(page.getByText('The invitation could not be cancelled. Try again.')).toBeVisible();
  // A failed cancel must not stop polling or discard the still-live invitation.
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  await expect(page.getByRole('img', { name: 'Pairing QR code' })).toBeVisible();
  await expect(page.locator('code.invitation')).toHaveText(
    'whalerein://pair?v=1&access=https%3A%2F%2Faccess.example.test&host=host-test-1&token=0123456789abcdef0123456789abcdef&exp=4102444800'
  );
  await expect
    .poll(async () => (await calls(page, 'pairing_status')).length, { timeout: 3000 })
    .toBeGreaterThan(statusBefore);
  await expect
    .poll(async () => (await calls(page, 'owner_snapshot')).length, { timeout: 3000 })
    .toBeGreaterThan(ownerBefore);
  assert.equal((await calls(page, 'close_window')).length, 0);
});

test('Pairing window applies no queued state after close and leaves no polling timer', async (t) => {
  const page = await windowTest(t, { route: '/pairing', scenario: 'standalone' });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  await expect.poll(async () => (await calls(page, 'owner_snapshot')).length).toBe(1);
  // A claim event starts a status read and keeps it in flight across the close.
  await page.evaluate(() => window.__whaleReinHubMock.holdNextPairingStatus());
  const statusBefore = (await calls(page, 'pairing_status')).length;
  await page.evaluate(() => window.__whaleReinHubMock.finishPairingClaim());
  await expect
    .poll(async () => (await calls(page, 'pairing_status')).length)
    .toBe(statusBefore + 1);
  // The native close round trip is slow, so the webview is still mounted when
  // the close is requested.
  await page.evaluate(() => window.__whaleReinHubMock.holdNextWindowClose());
  await button(page, 'Close window').click();
  await waitForCall(page, 'close_window', { label: 'pairing' });
  // A state event queued after close must start neither a status read nor an
  // owner refresh, and the cleared timer must not poll either.
  await page.evaluate(() => window.__whaleReinHubMock.finishPairingClaim());
  await page.waitForTimeout(1400);
  assert.equal((await calls(page, 'pairing_status')).length, statusBefore + 1);
  assert.equal((await calls(page, 'owner_snapshot')).length, 1);
  await expect(page.getByRole('region', { name: 'Pairing request from New phone' })).toHaveCount(0);
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  // The read that started before the close settles stale; it applies nothing.
  await page.evaluate(() => window.__whaleReinHubMock.releasePairingStatus());
  await page.waitForTimeout(200);
  assert.equal((await calls(page, 'owner_snapshot')).length, 1);
  await expect(page.getByRole('region', { name: 'Pairing request from New phone' })).toHaveCount(0);
  await page.evaluate(() => window.__whaleReinHubMock.releaseWindowClose());
  await expect(page.getByText('This window is closed')).toBeVisible();
});

test('Pairing window polls correctly after it is closed and reopened', async (t) => {
  const page = await windowTest(t, { route: '/pairing', scenario: 'standalone' });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  await button(page, 'Close window').click();
  await expect(page.getByText('This window is closed')).toBeVisible();
  await page.waitForTimeout(200);
  const closed = (await calls(page, 'pairing_status')).length;
  await page.waitForTimeout(1200);
  assert.equal(
    (await calls(page, 'pairing_status')).length,
    closed,
    'a closed window must not keep polling'
  );
  // Reopening the window creates a fresh webview document, exactly like the
  // native window being recreated from the tray.
  await page.reload();
  await page.waitForFunction(() => Boolean(window.__whaleReinHubMock));
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  await expect(page.getByRole('img', { name: 'Pairing QR code' })).toBeVisible();
  const reopened = (await calls(page, 'pairing_status')).length;
  await expect
    .poll(async () => (await calls(page, 'pairing_status')).length, { timeout: 3000 })
    .toBeGreaterThan(reopened);
});

test('Pairing window preserves a long valid invitation through bridge projection and QR encoding', async (t) => {
  const page = await fixturePage(t, { viewport: { width: 520, height: 544 } });
  // Boot the real app so the invitation crosses the production Tauri bridge
  // projection (`projectPairingInfo`) before PairingWindow renders it.
  await page.addInitScript((invitation) => {
    const listeners = [];
    window.__TAURI_INTERNALS__ = {
      transformCallback(callback) {
        listeners.push(callback);
        return listeners.length;
      },
      async invoke(command) {
        if (command === 'plugin:event|listen') return listeners.length;
        if (command === 'plugin:event|unlisten') return null;
        if (command === 'begin_standalone_pairing') {
          return {
            invitation,
            fingerprint: '4F2A9C1D77B03E58',
            expiresAtUnixMs: Date.now() + 10 * 60 * 1000
          };
        }
        if (command === 'pairing_status') return { state: 'waiting', detail: null };
        if (command === 'owner_snapshot') {
          return { clients: [], paired_devices: [], pairing_requests: [] };
        }
        return null;
      }
    };
  }, LONG_PAIRING_INVITATION);
  await page.goto(`${harness.baseURL}/#/pairing`);
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  assert.ok(LONG_PAIRING_INVITATION.length > 512);
  await expect(page.locator('code.invitation')).toHaveText(LONG_PAIRING_INVITATION);
  // The QR must encode the full invitation, not the first 512 characters: the
  // two payloads produce different module counts.
  const expected = encodeQr(LONG_PAIRING_INVITATION, { ecc: 'M', border: 2 });
  await expect(page.locator('.qr span.filled')).toHaveCount(
    expected.data.flat().filter(Boolean).length
  );
});

test('Native Hub bridge projects wire snapshots and keeps RPC identities intact', async (t) => {
  const page = await fixturePage(t);
  // Load just the real bridge with a Tauri IPC double. The ordinary UI
  // fixtures deliberately bypass this boundary with a mock HubBridge.
  await page.route('**/bridge-contract', (route) =>
    route.fulfill({ contentType: 'text/html', body: '' })
  );
  await page.goto(harness.baseURL + '/bridge-contract');
  const result = await page.evaluate(async (moduleUrl) => {
    const source = { id: 'source-1', remoteEnabled: true, appServer: { state: 'ready' } };
    const replies = {
      runtime_snapshot: {
        schema_version: 2,
        schemaVersion: 1,
        cloud: { state: 'ready' },
        sources: [null, {}, { name: 'Example source', state: 'attached' }],
        channels: [null, {}, { id: 'channel-1', state: 'open' }],
        watches: [null, {}, { id: 'watch-1', state: 'active', replacements: 3 }],
        recent_errors: [null, {}, { trace_id: 'trace-1', layer: 'unknown-kind' }]
      },
      owner_snapshot: {
        clients: [
          { device_id: 'invalid id' },
          { device_id: 'device-1', agents: [{ agent_id: 'agent-1' }, { agent_id: 'invalid id' }] }
        ],
        paired_devices: [{ device_id: 'device-1', connected: true }, { device_id: null }],
        pairing_requests: [
          { claim_id: 'claim-1', device_id: 'device-2', key_fingerprint: 'aa:bb:cc' },
          { claim_id: 'claim-2', device_id: 'device-2', key_fingerprint: 'invalid' }
        ]
      },
      owner_agent_incarnation: { current_instance_id: 'instance-1', started_at_unix_ms: 42 },
      diagnostics_endpoint: { endpoint: '[::1]:31234' },
      service_settings: {
        mode: 'standalone',
        standaloneRelay: 'wss://relay.example.invalid/v1/ws'
      },
      sign_in_status: { state: 'waiting', url: 'https://example.invalid/login' },
      list_sources: [null, {}, source],
      apply_dsh_app_server: { sources: [source], restartRequired: true },
      connect_codex: { state: 'connected', sources: [source] },
      set_source_remote_enabled: [source],
      begin_standalone_pairing: { invitation: 'fixture id', expiresAtUnixMs: 42 },
      pairing_status: { state: 'waiting' },
      confirm_native: true,
      export_diagnostics: true
    };
    const invocations = [];
    const listeners = [];
    window.__TAURI_INTERNALS__ = {
      transformCallback(callback) {
        listeners.push(callback);
        return listeners.length;
      },
      async invoke(command, args) {
        invocations.push([command, args]);
        if (command === 'plugin:event|listen') return listeners.length;
        return replies[command];
      }
    };
    const { bridge } = await import(moduleUrl);
    const selected = [];
    await bridge.onConnectCodex((payload) => selected.push(payload));
    let refreshes = 0;
    await bridge.onStateChanged(() => refreshes++);
    for (const payload of [null, '', 'x'.repeat(257), 'source-1']) listeners[0]({ payload });
    listeners[1]({});

    const snapshot = await bridge.runtimeSnapshot();
    const owner = await bridge.ownerSnapshot();
    const incarnation = await bridge.ownerAgentIncarnation('agent-1');
    const diagnostics = await bridge.diagnosticsEndpoint();
    const settings = await bridge.serviceSettings();
    const signIn = await bridge.signInStatus();
    replies.sign_in_status = { state: 'waiting', url: 'https://example.invalid:0/login' };
    const zeroPortSignIn = await bridge.signInStatus();
    const sources = await bridge.listSources();
    const setup = await bridge.applyDshAppServer('source-1');
    const codex = await bridge.connectCodex('source-1');
    const shared = await bridge.setSourceRemoteEnabled('source-1', true);
    const invitation = await bridge.beginStandalonePairing();
    const pairing = await bridge.pairingStatus();
    await bridge.disconnectDevice('device-1');
    await bridge.revokeDevice('device-1');
    await bridge.decidePairing('claim-1', true);
    await bridge.switchServiceMode('cloud', 'production');
    await bridge.setStandaloneRelay('wss://relay.example.invalid/v1/ws');
    await bridge.beginCloudSignIn();
    await bridge.cancelCloudSignIn();
    await bridge.signOutCloud();
    const confirmed = await bridge.confirmNative('Fixture', 'Confirm fixture request');
    await bridge.openAdvancedWindow();
    const exported = await bridge.exportDiagnostics();
    await bridge.openLogsFolder();
    await bridge.openExternalUrl('https://example.invalid/');
    await bridge.restartCodexClient('source-1', 'cli');
    await bridge.cancelStandalonePairing();
    await bridge.openPairingWindow();
    await bridge.closeWindow();
    return {
      snapshot,
      owner,
      incarnation,
      diagnostics,
      settings,
      signIn,
      zeroPortSignIn,
      sources,
      setup,
      codex,
      shared,
      invitation,
      pairing,
      confirmed,
      exported,
      selected,
      refreshes,
      invocations
    };
  }, '/' + harness.bridgeModule);

  assert.equal(result.snapshot.schemaVersion, 2);
  assert.deepEqual(
    result.snapshot.sources.map((item) => item.label),
    ['Example source']
  );
  assert.deepEqual(
    result.snapshot.channels.map((item) => item.id),
    ['channel-1']
  );
  assert.deepEqual(
    result.snapshot.watches.map((item) => item.replacements),
    [3]
  );
  assert.deepEqual(
    result.snapshot.recentErrors.map((item) => item.layer),
    ['other']
  );
  assert.deepEqual(
    result.owner.clients.map((item) => item.deviceId),
    ['device-1']
  );
  assert.deepEqual(result.owner.clients[0].agents, [{ agentId: 'agent-1', name: 'Unnamed Agent' }]);
  assert.deepEqual(
    result.owner.pairedDevices.map((item) => item.connected),
    [true]
  );
  assert.deepEqual(
    result.owner.pairingRequests.map((item) => item.claimId),
    ['claim-1']
  );
  assert.equal(result.incarnation.currentInstanceId, 'instance-1');
  assert.equal(result.diagnostics.endpoint, '[::1]:31234');
  assert.equal(result.settings.standaloneRelay, 'wss://relay.example.invalid/v1/ws');
  assert.equal(result.signIn.url, 'https://example.invalid/login');
  assert.equal(result.zeroPortSignIn.url, null);
  assert.deepEqual(
    result.sources.map((item) => item.appServer.state),
    ['ready']
  );
  assert.deepEqual(result.setup, { sources: result.sources, restartRequired: true });
  assert.deepEqual(result.codex, { state: 'connected', sources: result.sources });
  assert.deepEqual(result.shared, result.sources);
  assert.equal(result.invitation.invitation, 'fixtureid');
  assert.equal(result.pairing.state, 'waiting');
  assert.equal(result.confirmed, true);
  assert.equal(result.exported, true);
  assert.deepEqual(result.selected, ['source-1']);
  assert.equal(result.refreshes, 1);
  assert.deepEqual(result.invocations.slice(-17), [
    ['disconnect_device', { deviceId: 'device-1' }],
    ['revoke_device', { deviceId: 'device-1' }],
    ['decide_pairing', { claimId: 'claim-1', approve: true }],
    ['switch_service_mode', { mode: 'cloud', cloudEnvironment: 'production' }],
    ['set_standalone_relay', { address: 'wss://relay.example.invalid/v1/ws' }],
    ['begin_cloud_sign_in', {}],
    ['cancel_cloud_sign_in', {}],
    ['sign_out_cloud', {}],
    ['confirm_native', { title: 'Fixture', message: 'Confirm fixture request' }],
    ['open_advanced_window', {}],
    ['export_diagnostics', {}],
    ['open_logs_folder', {}],
    ['open_external_url', { url: 'https://example.invalid/' }],
    ['restart_codex_client', { id: 'source-1', client: 'cli' }],
    ['cancel_standalone_pairing', {}],
    ['open_pairing_window', {}],
    ['close_window', { label: 'settings' }]
  ]);
});

test('Owner and source identifier projection follows the shared wire identifier contract', async (t) => {
  const page = await fixturePage(t);
  await page.route('**/owner-identifiers', (route) =>
    route.fulfill({ contentType: 'text/html', body: '' })
  );
  await page.goto(harness.baseURL + '/owner-identifiers');
  const result = await page.evaluate(async (moduleUrl) => {
    const device200 = 'd'.repeat(200);
    const claim128 = 'c'.repeat(128);
    const replies = {
      owner_snapshot: {
        clients: [
          { device_id: 'phone-1', agents: [{ agent_id: 'agent:1' }] },
          { device_id: 'laptop.example' },
          { device_id: 'dev:1' },
          { device_id: 'dev+1' },
          { device_id: 'dev/1' },
          { device_id: 'user@device' },
          { device_id: device200 },
          { device_id: device200 + 'x' },
          { device_id: 'bad|id' },
          { device_id: 'bad id' },
          { device_id: 'bad\u0001id' },
          { device_id: 'dév' }
        ],
        paired_devices: [{ device_id: 'laptop.example', connected: true }, { device_id: 'bad|id' }],
        pairing_requests: [
          { claim_id: 'claim:1', device_id: 'new.phone', key_fingerprint: 'AABBCCDD' },
          { claim_id: claim128, device_id: 'new-phone', key_fingerprint: 'AABBCCDD' },
          { claim_id: claim128 + 'x', device_id: 'new-phone', key_fingerprint: 'AABBCCDD' },
          { claim_id: 'bad|claim', device_id: 'new-phone', key_fingerprint: 'AABBCCDD' }
        ]
      },
      service_settings: {
        mode: 'standalone',
        standaloneRelay: 'relay.example.test:8443',
        hostId: 'h'.repeat(200)
      },
      owner_agent_incarnation: { current_instance_id: 'inc:1', started_at_unix_ms: 42 }
    };
    window.__TAURI_INTERNALS__ = {
      transformCallback() {
        return 1;
      },
      async invoke(command) {
        return replies[command];
      }
    };
    const { bridge } = await import(moduleUrl);
    const owner = await bridge.ownerSnapshot();
    const settings = await bridge.serviceSettings();
    const incarnation = await bridge.ownerAgentIncarnation('agent:1');
    replies.service_settings = { mode: 'standalone', hostId: 'bad|host' };
    const reservedHost = await bridge.serviceSettings();
    replies.service_settings = { mode: 'standalone', hostId: 'h'.repeat(201) };
    const longHost = await bridge.serviceSettings();
    replies.service_settings = { mode: 'standalone', hostId: 'studio.example.com' };
    const dottedHost = await bridge.serviceSettings();
    return {
      clients: owner.clients.map((client) => client.deviceId),
      clientAgents: owner.clients.flatMap((client) => client.agents.map((agent) => agent.agentId)),
      paired: owner.pairedDevices.map((device) => device.deviceId),
      claims: owner.pairingRequests.map((request) => request.claimId),
      requestDevices: owner.pairingRequests.map((request) => request.deviceId),
      hostId: settings.hostId,
      reservedHost: reservedHost.hostId,
      longHost: longHost.hostId,
      dottedHost: dottedHost.hostId,
      incarnation: incarnation?.currentInstanceId ?? null
    };
  }, '/' + harness.bridgeModule);

  assert.deepEqual(result.clients, [
    'phone-1',
    'laptop.example',
    'dev:1',
    'dev+1',
    'dev/1',
    'user@device',
    'd'.repeat(200)
  ]);
  assert.deepEqual(result.clientAgents, ['agent:1']);
  assert.deepEqual(result.paired, ['laptop.example']);
  assert.deepEqual(result.claims, ['claim:1', 'c'.repeat(128)]);
  assert.deepEqual(result.requestDevices, ['new.phone', 'new-phone']);
  assert.equal(result.hostId, 'h'.repeat(200));
  assert.equal(result.reservedHost, null);
  assert.equal(result.longHost, null);
  assert.equal(result.dottedHost, 'studio.example.com');
  assert.equal(result.incarnation, 'inc:1');
});

test('Endpoint URL projections use the shared Rust vector table', async (t) => {
  const vectors = JSON.parse(
    await readFile(
      new URL('../../../../proto/v1/endpoint_url_vectors.json', import.meta.url),
      'utf8'
    )
  );
  const page = await fixturePage(t);
  await page.route('**/endpoint-vectors', (route) =>
    route.fulfill({ contentType: 'text/html', body: '' })
  );
  await page.goto(harness.baseURL + '/endpoint-vectors');
  const result = await page.evaluate(
    async ({ moduleUrl, openable, relay }) => {
      const replies = {
        sign_in_status: { state: 'waiting', url: '' },
        service_settings: { mode: 'standalone', standaloneRelay: '' }
      };
      window.__TAURI_INTERNALS__ = {
        transformCallback() {
          return 1;
        },
        async invoke(command) {
          return replies[command];
        }
      };
      const { bridge } = await import(moduleUrl);
      const signIn = [];
      for (const value of [...openable.accepted, ...openable.rejected]) {
        replies.sign_in_status = { state: 'waiting', url: value };
        signIn.push((await bridge.signInStatus()).url !== null);
      }
      const relays = [];
      for (const value of [...relay.accepted, ...relay.rejected]) {
        replies.service_settings = { mode: 'standalone', standaloneRelay: value };
        relays.push((await bridge.serviceSettings()).standaloneRelay !== null);
      }
      return { signIn, relays };
    },
    { moduleUrl: '/' + harness.bridgeModule, openable: vectors.openable, relay: vectors.relay }
  );
  assert.deepEqual(result.signIn, [
    ...vectors.openable.accepted.map(() => true),
    ...vectors.openable.rejected.map(() => false)
  ]);
  assert.deepEqual(result.relays, [
    ...vectors.relay.accepted.map(() => true),
    ...vectors.relay.rejected.map(() => false)
  ]);
});

test('Endpoint URL projections use the shared Standalone access-origin vector table', async (t) => {
  // `validate_access_origin` (host/desktop/src/service.rs) and `safeOrigin`
  // enforce one Standalone origin policy. Driving the shipped projection with
  // the shared section pins acceptance, rejection and canonicalization, and
  // catches the UTF-16-code-unit vs UTF-8-byte length drift the table added.
  const vectors = JSON.parse(
    await readFile(
      new URL('../../../../proto/v1/endpoint_url_vectors.json', import.meta.url),
      'utf8'
    )
  );
  const page = await fixturePage(t);
  await page.route('**/access-origin-vectors', (route) =>
    route.fulfill({ contentType: 'text/html', body: '' })
  );
  await page.goto(harness.baseURL + '/access-origin-vectors');
  const result = await page.evaluate(
    async ({ moduleUrl, section }) => {
      const replies = {};
      window.__TAURI_INTERNALS__ = {
        transformCallback() {
          return 1;
        },
        async invoke(command) {
          return replies[command];
        }
      };
      const { bridge } = await import(moduleUrl);
      const project = async (value) => {
        replies.service_settings = {
          mode: 'standalone',
          cloudEnvironment: 'production',
          standalone: {
            accessOrigin: value,
            displayName: 'Studio',
            hostId: 'host-1',
            authorityId: 'authority-1'
          }
        };
        return (await bridge.serviceSettings()).standalone?.accessOrigin ?? null;
      };
      const accepted = [];
      for (const value of section.accepted) accepted.push(await project(value));
      const rejected = [];
      for (const value of section.rejected) rejected.push(await project(value));
      return { accepted, rejected };
    },
    { moduleUrl: '/' + harness.bridgeModule, section: vectors.access_origin }
  );
  assert.deepEqual(
    result.accepted,
    vectors.access_origin.accepted.map((value) => vectors.access_origin.normalized[value] ?? value)
  );
  assert.deepEqual(
    result.rejected,
    vectors.access_origin.rejected.map(() => null)
  );
});

test('Browser mock enrollment parser follows the Rust trim and URI rules', async (t) => {
  // The browser-only mock stands in for the native bridge in fixture runs; its
  // parser must agree with `parse_enrollment_uri` in
  // host/desktop/src/commands/standalone.rs. JavaScript `trim` differs from
  // Rust `str::trim` (U+0085 vs U+FEFF), and the hand-written URI regex missed
  // fragments, extra paths, host case and last-wins query pairs.
  const page = await fixturePage(t);
  await page.route('**/mock-enroll-parser', (route) =>
    route.fulfill({ contentType: 'text/html', body: '' })
  );
  await page.goto(harness.baseURL + '/mock-enroll-parser');
  const result = await page.evaluate(async (moduleUrl) => {
    const { bridge } = await import(moduleUrl);
    const token = 'A'.repeat(43);
    const access = encodeURIComponent('https://access.example.test');
    const code = (prefix = '', suffix = '', query = '') =>
      `${prefix}whalerein://enroll?v=1&access=${access}&token=${token}${query}${suffix}`;
    const cases = {
      plain: code(),
      spaced: `  ${code()}  `,
      nelEdges: code('\u0085', '\u0085'),
      feffPrefix: code('\uFEFF'),
      feffSuffix: code('', '\uFEFF'),
      fragment: code('', '#ignored'),
      extraPath: `whalerein://enroll/extra?v=1&access=${access}&token=${token}`,
      userinfo: `whalerein://user@enroll?v=1&access=${access}&token=${token}`,
      upperScheme: `WHALEREIN://enroll?v=1&access=${access}&token=${token}`,
      upperHost: `WHALEREIN://ENROLL?v=1&access=${access}&token=${token}`,
      duplicateVersionInvalid: code('', '', '&v=2'),
      duplicateVersionValid: `whalerein://enroll?v=2&v=1&access=${access}&token=${token}`,
      duplicateAccessInvalid: code(
        '',
        '',
        `&access=${encodeURIComponent('https://access.example.test?x=1')}`
      ),
      nonCanonicalToken: `whalerein://enroll?v=1&access=${access}&token=${'A'.repeat(42)}B`
    };
    const out = {};
    for (const [name, raw] of Object.entries(cases)) {
      const info = await bridge.parseStandaloneEnrollUri(raw);
      out[name] = {
        accessOrigin: info.accessOrigin,
        hasToken: info.hasToken,
        isInsecureHttp: info.isInsecureHttp,
        isValid: info.isValid
      };
    }
    return out;
  }, '/' + harness.bridgeModule);
  const valid = {
    accessOrigin: 'https://access.example.test',
    hasToken: true,
    isInsecureHttp: false,
    isValid: true
  };
  const invalid = {
    accessOrigin: '',
    hasToken: false,
    isInsecureHttp: false,
    isValid: false
  };
  assert.deepEqual(result, {
    plain: valid,
    spaced: valid,
    nelEdges: valid,
    feffPrefix: invalid,
    feffSuffix: invalid,
    fragment: valid,
    extraPath: valid,
    userinfo: valid,
    upperScheme: valid,
    upperHost: invalid,
    duplicateVersionInvalid: invalid,
    duplicateVersionValid: valid,
    duplicateAccessInvalid: invalid,
    nonCanonicalToken: invalid
  });
});

test('Browser mock relay setter mirrors the retired native command', async (t) => {
  // `set_standalone_relay` in host/desktop/src/commands/account.rs always
  // refuses: the enrollment code is the only write path for a self-hosted
  // server, and the bare `host:port` relay grammar survives only as a display
  // projection of the persisted legacy field. The browser mock must not keep
  // accepting a relay address that the native command rejects.
  const page = await fixturePage(t);
  await page.route('**/mock-relay-setter', (route) =>
    route.fulfill({ contentType: 'text/html', body: '' })
  );
  await page.goto(harness.baseURL + '/mock-relay-setter');
  const result = await page.evaluate(async (moduleUrl) => {
    const { bridge } = await import(moduleUrl);
    const errors = [];
    for (const address of ['relay.example.test:8443', 'wss://relay.example.test/v1/ws']) {
      errors.push(
        await bridge.setStandaloneRelay(address).then(
          () => null,
          (error) => error.message
        )
      );
    }
    const settings = await bridge.serviceSettings();
    return { errors, relay: settings.standaloneRelay };
  }, '/' + harness.bridgeModule);
  assert.deepEqual(result.errors, [
    'Relay addresses are no longer supported. Re-enroll this Hub with a new enrollment code from your self-hosted server.',
    'Relay addresses are no longer supported. Re-enroll this Hub with a new enrollment code from your self-hosted server.'
  ]);
  assert.equal(result.relay, null);
});

test('Endpoint URL projections enforce empty-port, origin-port and Rust Unicode rules', async (t) => {
  // Rust's shared endpoint grammar (`crates/endpoint::parse_raw` and
  // `validate_http_url`) rejects an empty port spelling (`host:`) and an
  // explicit port 0 for every endpoint kind. WHATWG `new URL` silently drops a
  // trailing colon, so the desktop projections must check the raw authority
  // before normalizing, or they report values no Rust validator will accept.
  // The same raw-input rule covers Rust's Unicode classes: a control character
  // (C0, DEL, C1) or any Unicode White_Space character is rejected, while a
  // format character such as U+FEFF is not whitespace to Rust and is accepted
  // (at the edges only Rust whitespace is trimmed).
  const page = await fixturePage(t);
  await page.route('**/port-spelling-contract', (route) =>
    route.fulfill({ contentType: 'text/html', body: '' })
  );
  await page.goto(harness.baseURL + '/port-spelling-contract');
  const result = await page.evaluate(
    async ({ moduleUrl, cases }) => {
      const replies = {};
      window.__TAURI_INTERNALS__ = {
        transformCallback() {
          return 1;
        },
        async invoke(command) {
          return replies[command];
        }
      };
      const { bridge } = await import(moduleUrl);

      const signIn = [];
      for (const value of cases.signIn) {
        replies.sign_in_status = { state: 'waiting', url: value };
        signIn.push((await bridge.signInStatus()).url);
      }

      const origins = [];
      for (const value of cases.origins) {
        replies.service_settings = {
          mode: 'standalone',
          cloudEnvironment: 'production',
          standalone: {
            accessOrigin: value,
            displayName: 'Studio',
            hostId: 'host-1',
            authorityId: 'authority-1'
          }
        };
        origins.push((await bridge.serviceSettings()).standalone?.accessOrigin ?? null);
      }

      const relays = [];
      for (const value of cases.relays) {
        replies.service_settings = { mode: 'standalone', standaloneRelay: value };
        relays.push((await bridge.serviceSettings()).standaloneRelay);
      }

      // The enrollment reply comes from the Rust parser, so this drives the
      // projection's own re-validation: a malformed origin must not become a
      // usable enrollment result just because the reply claimed `isValid`.
      const enroll = [];
      for (const value of cases.enrollOrigins) {
        replies.parse_standalone_enroll_uri = {
          accessOrigin: value,
          hasToken: true,
          isInsecureHttp: value.startsWith('http://'),
          isValid: true
        };
        const info = await bridge.parseStandaloneEnrollUri(
          'whalerein://enroll?v=1&access=x&token=y'
        );
        enroll.push({ accessOrigin: info.accessOrigin, isValid: info.isValid });
      }

      return { signIn, origins, relays, enroll };
    },
    {
      moduleUrl: '/' + harness.bridgeModule,
      cases: {
        signIn: [
          'https://example.test',
          'https://example.test:8443/path',
          'https://example.test:443/path',
          'http://127.0.0.1:18090/status',
          'https://example.test:/path',
          'https://example.test:',
          'http://127.0.0.1:/status',
          'https://example.test:0/',
          'https://example.test/a\uFEFFb',
          'https://example.test/path\uFEFF',
          'https://exa\uFEFFmple.test/',
          'https://example.test/a\u200bb',
          '\u0085https://example.test/path',
          'https://example.test/path\u0085',
          '\u00a0https://example.test/path\u00a0',
          'https://example.test/a\u0085b',
          'https://example.test/a\u0080b',
          'https://example.test/path\u0080',
          '\uFEFFhttps://example.test/path',
          'https://example.test/' + 'é'.repeat(1100)
        ],
        origins: [
          'https://access.example.test',
          'https://access.example.test/',
          'https://access.example.test:8443',
          'http://192.168.1.20:8080',
          'http://127.0.0.1:8080',
          'https://access.example.test:0',
          'https://access.example.test:0/',
          'https://access.example.test:/',
          'https://access.example.test:',
          'https://[::1]:0',
          'https://access.example.test\u0085',
          'https://access.example.test\uFEFF',
          'https://access.example.test\uFEFF/',
          'https://access.example.test/\uFEFF',
          'https://access.example.test/\u0085',
          '\uFEFFhttps://access.example.test',
          'https://access.example.test?a=1',
          'https://access.example.test#frag',
          'https://access.example.test?',
          'https://access.example.test#',
          'https://access.example.test/?#',
          'https://access.example.test/a\u0085b'
        ],
        relays: [
          'wss://relay.example.test/v1/ws',
          'wss://relay.example.test:8443/v1/ws',
          'ws://127.0.0.1:8443/v1/ws',
          'relay.example.test:8443',
          'wss://relay.example.test:/v1/ws',
          'ws://127.0.0.1:/v1/ws',
          'relay.example.test:',
          'ws://127.0.0.1:8443/a b',
          'ws://127.0.0.1:8443/a\tb',
          '\u0085wss://relay.example.test/v1/ws',
          'wss://relay.example.test/v1/ws\u0085',
          'wss://relay.example.test/a\u0085b',
          'wss://relay.example.test/a\u0080b',
          'relay.example.test:8443\u0085',
          'relay.example.test:8443\u0080'
        ],
        enrollOrigins: [
          'https://access.example.test',
          'http://192.168.1.20:8080',
          'https://access.example.test:/',
          'https://access.example.test:0',
          'https://access.example.test?x=1',
          'https://access.example.test#frag',
          'https://access.example.test?',
          'https://access.example.test#',
          'https://access.example.test\u0085',
          'https://access.example.test/\uFEFF'
        ]
      }
    }
  );
  assert.deepEqual(result.signIn, [
    'https://example.test/',
    'https://example.test:8443/path',
    'https://example.test/path',
    'http://127.0.0.1:18090/status',
    null,
    null,
    null,
    null,
    'https://example.test/a%EF%BB%BFb',
    'https://example.test/path%EF%BB%BF',
    'https://example.test/',
    'https://example.test/a%E2%80%8Bb',
    'https://example.test/path',
    'https://example.test/path',
    'https://example.test/path',
    null,
    null,
    null,
    null,
    null
  ]);
  assert.deepEqual(result.origins, [
    'https://access.example.test',
    'https://access.example.test',
    'https://access.example.test:8443',
    'http://192.168.1.20:8080',
    'http://127.0.0.1:8080',
    null,
    null,
    null,
    null,
    null,
    'https://access.example.test',
    'https://access.example.test',
    'https://access.example.test',
    null,
    'https://access.example.test',
    null,
    null,
    null,
    null,
    null,
    null,
    null
  ]);
  assert.deepEqual(result.relays, [
    'wss://relay.example.test/v1/ws',
    'wss://relay.example.test:8443/v1/ws',
    'ws://127.0.0.1:8443/v1/ws',
    'relay.example.test:8443',
    null,
    null,
    null,
    null,
    null,
    'wss://relay.example.test/v1/ws',
    'wss://relay.example.test/v1/ws',
    null,
    null,
    'relay.example.test:8443',
    null
  ]);
  assert.deepEqual(result.enroll, [
    { accessOrigin: 'https://access.example.test', isValid: true },
    { accessOrigin: 'http://192.168.1.20:8080', isValid: true },
    { accessOrigin: '', isValid: false },
    { accessOrigin: '', isValid: false },
    { accessOrigin: '', isValid: false },
    { accessOrigin: '', isValid: false },
    { accessOrigin: '', isValid: false },
    { accessOrigin: '', isValid: false },
    { accessOrigin: 'https://access.example.test', isValid: true },
    { accessOrigin: '', isValid: false }
  ]);
});

test('Manual enrollment rejects server URLs with unusable ports', async (t) => {
  // The browser-only mock mirrors the Rust enrollment parser; an empty port
  // (`host:`) or explicit port 0 is rejected by `validate_access_origin`, so
  // the manual form must not report "Server recognized" or enable Connect.
  const page = await windowTest(t, { scenario: 'signed-out' });
  await openEnrollDialog(page);
  await button(page, 'Enter the URL and token manually').click();
  const serverUrl = page.getByLabel('Server URL');
  await page.getByLabel('Enrollment token').fill(ENROLL_TOKEN);
  for (const invalid of [
    'https://access.example.test:/',
    'https://access.example.test:0',
    'https://access.example.test?x=1',
    'https://access.example.test#frag',
    'https://access.example.test?',
    'https://access.example.test#'
  ]) {
    await serverUrl.fill(invalid);
    await expect(page.getByRole('alert'), `URL ${invalid}`).toHaveText(
      'Enter a valid server URL and enrollment token.'
    );
    await expect(button(page, 'Connect and verify')).toBeDisabled();
    await expect(page.getByText(/Server recognized:/)).toHaveCount(0);
  }
  await serverUrl.fill('https://access.example.test');
  await expect(page.getByRole('alert')).toHaveCount(0);
  await expect(page.getByText(/Server recognized:/)).toBeVisible();
  await expect(button(page, 'Connect and verify')).toBeEnabled();
});

test('An expired pairing invitation can be replaced and cancelled with the keyboard', async (t) => {
  const page = await windowTest(t, { route: '/pairing', pairing: 'expired' });
  await expect(page.getByText('Invitation expired', { exact: true })).toBeVisible();
  await button(page, 'Create a new invitation').click();
  await expect(button(page, 'Cancel pairing')).toBeVisible();
  assert.equal((await calls(page, 'begin_standalone_pairing')).length, 2);
  await page.evaluate(() => window.__whaleReinHubMock.setNativeConfirmation(true));
  await page.keyboard.press('Escape');
  await expect.poll(async () => (await calls(page, 'cancel_standalone_pairing')).length).toBe(1);
  await waitForCall(page, 'close_window', { label: 'pairing' });
});

test('Pairing shows a recoverable error when the Host loses connectivity', async (t) => {
  const page = await windowTest(t, { route: '/pairing', scenario: 'network-error' });
  await expect(page.getByText("Standalone pairing couldn't start", { exact: true })).toBeVisible();
  await page.evaluate(() => window.__whaleReinHubMock.setNetwork('ok'));
  await button(page, 'Try again').click();
  await expect(button(page, 'Cancel pairing')).toBeVisible();
  await page.evaluate(() => window.__whaleReinHubMock.setNetwork('error'));
  await expect(page.getByText('Pairing stopped', { exact: true })).toBeVisible();
  await page.keyboard.press('Escape');
  assert.equal((await calls(page, 'cancel_standalone_pairing')).length, 0);
  await waitForCall(page, 'close_window', { label: 'pairing' });
});

test('Pairing request errors clear when the request list empties or changes', async (t) => {
  const page = await windowTest(t, { scenario: 'standalone', owner: 'devices' });
  await page.evaluate(() => window.__whaleReinHubMock.finishPairingClaim());
  const request = page.getByRole('region', { name: 'Pairing request from New phone' });
  await expect(request).toBeVisible();
  await page.evaluate(() => window.__whaleReinHubMock.setNetwork('error'));
  await request.getByRole('button', { name: 'Approve', exact: true }).click();
  await expect(page.getByRole('alert')).toContainText('could not reach its local service');
  // The request expires or is rejected on another owner surface.
  await page.evaluate(() => {
    window.__whaleReinHubMock.setNetwork('ok');
    window.__whaleReinHubMock.decidePairingElsewhere(false);
  });
  await expect(page.getByText('Pairing requests', { exact: true })).toHaveCount(0);
  await expect(page.getByRole('alert')).toHaveCount(0);
  // A later claim does not resurrect the error from the removed request.
  await page.evaluate(() => window.__whaleReinHubMock.finishPairingClaim());
  await expect(page.getByRole('region', { name: 'Pairing request from New phone' })).toBeVisible();
  await expect(page.getByRole('alert')).toHaveCount(0);
});

test('Advanced renames the Hub, keeps the CA state and disconnects the server', async (t) => {
  const page = await windowTest(t, { route: '/advanced', scenario: 'standalone' });
  const connection = page.getByRole('region', { name: 'Connection' });
  await expect(connection).toContainText('https://access.example.test');
  await expect(connection).toContainText('Uses the system certificate trust store');
  const name = page.getByLabel('Display name');
  await expect(name).toHaveValue('Studio Mac');
  await expect(button(page, 'Save name')).toBeDisabled();
  await name.fill('');
  await expect(button(page, 'Save name')).toBeDisabled();
  await name.fill('Lab Mac');
  await expect(button(page, 'Save name')).toBeEnabled();
  await button(page, 'Save name').click();
  await waitForCall(page, 'update_standalone_display_name', { name: 'Lab Mac' });
  await expect(connection).toContainText('Display name · Lab Mac');
  await expect(name).toHaveValue('Lab Mac');

  // A failed save keeps the draft and explains itself inline.
  await page.evaluate(() => window.__whaleReinHubMock.setDisplayNameFailure(true));
  await name.fill('Broken name');
  await button(page, 'Save name').click();
  await expect(connection.getByRole('alert')).toContainText(
    'The display name could not be saved. Try again.'
  );
  await page.evaluate(() => window.__whaleReinHubMock.setDisplayNameFailure(false));
  await button(page, 'Save name').click();
  await waitForCall(page, 'update_standalone_display_name', { name: 'Broken name' });
  await expect(connection.getByRole('alert')).toHaveCount(0);

  // Disconnect confirms, surfaces a failure, then clears the binding.
  await page.evaluate(() => window.__whaleReinHubMock.setDisconnectFailure(true));
  await button(page, 'Disconnect server…').click();
  await waitForCall(page, 'confirm_native', {
    title: 'Disconnect the self-hosted server?',
    message: 'This Hub will stop relaying through Broken name.'
  });
  await expect(page.getByText(/could not be disconnected/)).toBeVisible();
  await page.evaluate(() => window.__whaleReinHubMock.setDisconnectFailure(false));
  await button(page, 'Disconnect server…').click();
  await waitForCall(page, 'disconnect_standalone_server', null);
  await expect(connection.getByText('No self-hosted server connected')).toBeVisible();
});

test('Display names accept 120 Unicode characters and reject control characters', async (t) => {
  const page = await windowTest(t, { route: '/advanced', scenario: 'standalone' });
  const connection = page.getByRole('region', { name: 'Connection' });
  const name = page.getByLabel('Display name');
  const save = button(page, 'Save name');
  const emoji = '😀'.repeat(70);

  // Rust counts Unicode scalar values, so 70 emoji are 70 of the 120 characters.
  await name.fill(emoji);
  await expect(save).toBeEnabled();
  await save.click();
  await waitForCall(page, 'update_standalone_display_name', { name: emoji });
  await expect(connection).toContainText(emoji);

  // The boundary is characters, not UTF-16 code units (120 emoji = 240 units).
  await name.fill('😀'.repeat(120));
  await expect(save).toBeEnabled();
  await name.fill('😀'.repeat(121));
  await expect(save).toBeDisabled();
  await expect(connection.getByRole('alert')).toContainText('120 characters or fewer');

  // C1 controls are rejected by the backend; U+0085 is Unicode whitespace and
  // collapses exactly like Rust's split_whitespace normalization.
  await name.fill('A\u009fB');
  await expect(save).toBeDisabled();
  await expect(connection.getByRole('alert')).toContainText('120 characters or fewer');
  await name.fill('A\u0085B');
  await expect(save).toBeEnabled();
  await expect(connection.getByRole('alert')).toHaveCount(0);
  await save.click();
  await waitForCall(page, 'update_standalone_display_name', { name: 'A B' });
  await expect(connection).toContainText('Display name · A B');

  // The enrollment dialog shares the same predicate.
  const enroll = await windowTest(t, { scenario: 'signed-out' });
  await openEnrollDialog(enroll);
  await enroll.getByLabel('Host enrollment code').fill(enrollCode('https://access.example.test'));
  await expect(enroll.getByText(/Server recognized:/)).toBeVisible();
  const enrollName = enroll.getByLabel("This computer's display name");
  await enrollName.fill('😀'.repeat(70));
  await expect(button(enroll, 'Connect and verify')).toBeEnabled();
  await enrollName.fill('😀'.repeat(121));
  await expect(button(enroll, 'Connect and verify')).toBeDisabled();
  await enrollName.fill('A\u009fB');
  await expect(button(enroll, 'Connect and verify')).toBeDisabled();
});

test('A deprecated host:port relay prompts re-enrollment in Settings, Advanced and Pairing', async (t) => {
  const settings = await windowTest(t, { scenario: 'standalone-legacy' });
  await expect(settings.getByText('Older relay configuration', { exact: true })).toBeVisible();
  await expect(settings.getByText(/no longer supported/)).toBeVisible();
  await expect(settings.getByLabel('Relay address')).toHaveCount(0);
  // A legacy relay is still an unbound Standalone selection: sharing stays
  // paused until the owner re-enrolls, so a checked row must not look actionable.
  await expect(
    settings.getByText('Connect a self-hosted server to change which agents are shared.')
  ).toBeVisible();
  const legacyRow = settings.locator('li.agent').filter({ hasText: 'Codex · Studio Mac' });
  await expect(legacyRow.getByRole('switch')).toBeChecked();
  await expect(legacyRow.getByRole('switch')).toBeDisabled();
  await expect(legacyRow).toContainText('Paused until server connected');
  await button(settings, 'Re-enroll with a new code').click();
  await expect(settings.getByRole('dialog')).toBeVisible();
  await button(settings, 'Cancel').click();
  await expect(settings.getByRole('dialog')).toHaveCount(0);

  const advanced = await windowTest(t, { route: '/advanced', scenario: 'standalone-legacy' });
  const connection = advanced.getByRole('region', { name: 'Connection' });
  await expect(connection.getByText('Older relay configuration', { exact: true })).toBeVisible();
  await expect(connection.getByRole('button', { name: 'Re-enroll with a new code' })).toBeVisible();
  await expect(advanced.getByLabel('Relay address')).toHaveCount(0);

  const pairing = await windowTest(t, { route: '/pairing', scenario: 'standalone-legacy' });
  await expect(pairing.getByText('Older relay configuration', { exact: true })).toBeVisible();
  await expect(pairing.getByText(/old relay address/)).toBeVisible();
  await button(pairing, 'Open Advanced settings').click();
  await waitForCall(pairing, 'open_advanced_window', null);
});

test('Switching back to Standalone reuses the dormant enrollment', async (t) => {
  const page = await windowTest(t, {
    route: '/advanced',
    scenario: 'standalone',
    owner: 'devices'
  });
  const connection = page.getByRole('region', { name: 'Connection' });
  await expect(connection).toContainText('https://access.example.test');
  await button(page, 'Use Cloud').click();
  await waitForCall(page, 'confirm_native', {
    title: 'Use WhaleRein Cloud?',
    message:
      'This computer will stop using the self-hosted server. 2 connected devices will disconnect.'
  });
  await waitForCall(page, 'switch_service_mode', { mode: 'cloud', cloudEnvironment: 'production' });
  await expect(connection).toContainText('WhaleRein Cloud');

  await button(page, 'Switch to Standalone').click();
  await waitForCall(page, 'confirm_native', {
    title: 'Switch to Standalone?',
    message: 'This computer will use a self-hosted WhaleRein Access server.'
  });
  await waitForCall(page, 'switch_service_mode', {
    mode: 'standalone',
    cloudEnvironment: 'production'
  });
  // The one-time enrollment stays dormant while Cloud is selected and is
  // reused on return: there is nothing left to enroll.
  await expect(page.getByRole('dialog')).toHaveCount(0);
  await expect(connection).toContainText('https://access.example.test');
  await expect(connection).toContainText('Display name · Studio Mac');
});

test('Cloud account state does not leak into the Standalone Settings view', async (t) => {
  const page = await windowTest(t, { route: '/advanced', scenario: 'cloud', owner: 'devices' });
  await button(page, 'Switch to Standalone').click();
  const dialog = page.getByRole('dialog');
  await expect(dialog.getByRole('heading', { name: 'Connect a self-hosted server' })).toBeVisible();
  await button(page, 'Cancel').click();
  await expect(dialog).toHaveCount(0);
  await page.evaluate(() => {
    window.location.hash = '#/settings';
  });
  await expect(
    page.getByRole('heading', { name: 'Self-hosted server', exact: true })
  ).toBeVisible();
  await expect(page.getByText('operator@example.test')).toHaveCount(0);
  // No self-hosted server is bound yet, so Standalone has no device list; the
  // dormant Cloud account must not render its devices into this view.
  await expect(page.getByRole('region', { name: 'Devices' })).toHaveCount(0);
  await expect(page.getByText('Work phone')).toHaveCount(0);
});

test('Self-hosted enrollment runs the three-step diagnostics and pairs the first phone', async (t) => {
  const page = await windowTest(t, { scenario: 'signed-out' });
  await openEnrollDialog(page);
  await expect(page.getByLabel("This computer's display name")).toHaveValue('Studio Mac');
  await page.getByLabel('Host enrollment code').fill(enrollCode('https://access.example.test'));
  await expect(page.getByText(/Server recognized:/)).toBeVisible();
  await button(page, 'Connect and verify').click();
  await waitForCall(page, 'enroll_standalone_server', {
    displayName: 'Studio Mac',
    hasCa: false
  });
  const diagnostics = page.getByRole('region', { name: 'Enrollment diagnostics' });
  for (const id of ['transport', 'token', 'ws']) {
    await expect(diagnostics.locator(`[data-step="${id}"]`)).toHaveAttribute('data-status', 'ok');
  }
  await expect(page.getByText('Self-hosted server connected', { exact: true })).toBeVisible();
  await expect(
    page.getByText('Reached access.example.test and trusted its certificate.')
  ).toBeVisible();
  await button(page, 'Pair the first phone').click();
  await waitForCall(page, 'open_pairing_window', null);
  await expect(page).toHaveURL(/#\/pairing$/);
});

test('A rejected self-signed certificate opens CA import and retries successfully', async (t) => {
  const page = await windowTest(t, { scenario: 'signed-out' });
  await page.evaluate(() => window.__whaleReinHubMock.setEnrollOutcome('tls_fail'));
  await openEnrollDialog(page);
  await page.getByLabel('Host enrollment code').fill(enrollCode('https://nas.example.test:8443'));
  await button(page, 'Connect and verify').click();
  const transport = page.locator('[data-step="transport"]');
  await expect(transport).toHaveAttribute('data-status', 'failed');
  await expect(transport).toContainText('not trusted');
  await expect(page.getByText(/Import the self-signed CA certificate/)).toBeVisible();
  // A TLS failure opens the collapsible CA section automatically.
  const caFile = page.getByLabel('CA certificate file');
  await expect(caFile).toBeVisible();
  await caFile.setInputFiles({
    name: 'broken.pem',
    mimeType: 'application/x-pem-file',
    buffer: Buffer.from('not a certificate')
  });
  await expect(page.getByText('That file does not contain a PEM certificate.')).toBeVisible();
  await caFile.setInputFiles({
    name: 'large.pem',
    mimeType: 'application/x-pem-file',
    buffer: Buffer.alloc(300 * 1024, 0x41)
  });
  await expect(page.getByText('The CA certificate file is larger than 256 KiB.')).toBeVisible();
  await caFile.setInputFiles({
    name: 'ca.pem',
    mimeType: 'application/x-pem-file',
    buffer: Buffer.from(CA_PEM)
  });
  await expect(page.getByText('Selected ca.pem')).toBeVisible();
  await page.evaluate(() => window.__whaleReinHubMock.setEnrollOutcome('ok'));
  await button(page, 'Connect and verify').click();
  await waitForCall(page, 'enroll_standalone_server', {
    displayName: 'Studio Mac',
    hasCa: true
  });
  await expect(page.getByText('Self-hosted server connected', { exact: true })).toBeVisible();
  await button(page, 'Done').click();
  await expect(page.getByRole('dialog')).toHaveCount(0);
});

test('Enrollment accepts manual URL and token entry and validates pasted CA text', async (t) => {
  const page = await windowTest(t, { scenario: 'signed-out' });
  await openEnrollDialog(page);
  await page.getByLabel('Host enrollment code').fill('not-an-enrollment-code');
  await expect(page.getByText(/This is not a valid enrollment code/)).toBeVisible();
  await expect(button(page, 'Connect and verify')).toBeDisabled();
  await button(page, 'Enter the URL and token manually').click();
  await page.getByLabel('Server URL').fill('https://access.example.test');
  await page.getByLabel('Enrollment token').fill(ENROLL_TOKEN);
  await expect(page.getByText(/Server recognized:/)).toBeVisible();

  // A pasted CA must contain a certificate before the Hub contacts the server.
  await page.getByRole('button', { name: /Custom CA certificate/ }).click();
  await button(page, 'Paste PEM text').click();
  await page.getByLabel('CA certificate PEM').fill('not a pem');
  await button(page, 'Connect and verify').click();
  await expect(
    page.getByText('The CA certificate must be PEM text that contains a certificate.')
  ).toBeVisible();
  assert.equal((await calls(page, 'enroll_standalone_server')).length, 0);
  await page.getByLabel('CA certificate PEM').fill(CA_PEM);
  await button(page, 'Connect and verify').click();
  await waitForCall(page, 'enroll_standalone_server', {
    displayName: 'Studio Mac',
    hasCa: true
  });
  await expect(page.getByText('Self-hosted server connected', { exact: true })).toBeVisible();
});

test('Manual enrollment only reports an error once both fields are present', async (t) => {
  const page = await windowTest(t, { scenario: 'signed-out' });
  await openEnrollDialog(page);
  await button(page, 'Enter the URL and token manually').click();
  // Switching modes builds an empty whalerein:// URI; that must not be reported
  // as an invalid single enrollment code before the owner types anything.
  await expect(page.getByRole('alert')).toHaveCount(0);
  await page.getByLabel('Server URL').fill('https://access.example.test');
  await expect(page.getByRole('alert')).toHaveCount(0);
  await page.getByLabel('Enrollment token').fill('not-a-token');
  await expect(page.getByRole('alert')).toHaveText(
    'Enter a valid server URL and enrollment token.'
  );
  await expect(button(page, 'Connect and verify')).toBeDisabled();
  await page.getByLabel('Enrollment token').fill(ENROLL_TOKEN);
  await expect(page.getByRole('alert')).toHaveCount(0);
  await expect(page.getByText(/Server recognized:/)).toBeVisible();
  await expect(button(page, 'Connect and verify')).toBeEnabled();
});

test('A reverse proxy that drops the WebSocket upgrade gets a specific hint', async (t) => {
  const page = await windowTest(t, { scenario: 'signed-out' });
  await page.evaluate(() => window.__whaleReinHubMock.setEnrollOutcome('ws_fail'));
  await openEnrollDialog(page);
  await page.getByLabel('Host enrollment code').fill(enrollCode('https://relay.example.test'));
  await button(page, 'Connect and verify').click();
  await expect(page.locator('[data-step="transport"]')).toHaveAttribute('data-status', 'ok');
  await expect(page.locator('[data-step="token"]')).toHaveAttribute('data-status', 'ok');
  const ws = page.locator('[data-step="ws"]');
  await expect(ws).toHaveAttribute('data-status', 'failed');
  await expect(ws).toContainText('rejected the WebSocket handshake');
  await expect(page.getByText(/forwards the Upgrade and Connection headers/)).toBeVisible();
  await expect(page.getByText('Self-hosted server connected', { exact: true })).toHaveCount(0);
});

test('Expired, used and rate-limited enrollment codes each explain the next step', async (t) => {
  const cases = [
    ['expired', 'expired before it was redeemed', 'Generate a new one on the server'],
    ['used', 'already used by another Host', 'Generate a new one on the server'],
    ['rate_limited', 'rate limiting requests', 'Wait a minute, then try again.']
  ];
  for (const [outcome, message, hint] of cases) {
    const page = await windowTest(t, { scenario: 'signed-out' });
    await page.evaluate((value) => window.__whaleReinHubMock.setEnrollOutcome(value), outcome);
    await openEnrollDialog(page);
    await page.getByLabel('Host enrollment code').fill(enrollCode('https://access.example.test'));
    await button(page, 'Connect and verify').click();
    const token = page.locator('[data-step="token"]');
    await expect(token).toHaveAttribute('data-status', 'failed');
    await expect(token).toContainText(message);
    await expect(
      page.getByText(new RegExp(hint.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')))
    ).toBeVisible();
    await expect(page.locator('[data-step="ws"]')).toHaveAttribute('data-status', 'skipped');
  }
});

test('A local-network timeout points at the address and the network', async (t) => {
  const page = await windowTest(t, { scenario: 'signed-out' });
  await page.evaluate(() => window.__whaleReinHubMock.setEnrollOutcome('lan_timeout'));
  await openEnrollDialog(page);
  await page.getByLabel('Host enrollment code').fill(enrollCode('https://192.168.1.10:8443'));
  await button(page, 'Connect and verify').click();
  const transport = page.locator('[data-step="transport"]');
  await expect(transport).toHaveAttribute('data-status', 'failed');
  await expect(transport).toContainText('timed out');
  await expect(page.getByText(/did not answer in time/)).toBeVisible();
  await expect(page.locator('[data-step="token"]')).toHaveAttribute('data-status', 'skipped');
});

test('An http:// enrollment code warns before connecting and connects after confirmation', async (t) => {
  const page = await windowTest(t, { scenario: 'signed-out' });
  await openEnrollDialog(page);
  await page.getByLabel('Host enrollment code').fill(enrollCode('http://192.168.1.10:8080'));
  await expect(page.getByText('Unencrypted HTTP connection', { exact: true })).toBeVisible();
  await expect(page.getByText(/not protected in transit/)).toBeVisible();
  await expect(button(page, 'Connect anyway')).toBeEnabled();
  await button(page, 'Connect anyway').click();
  await waitForCall(page, 'enroll_standalone_server', {
    displayName: 'Studio Mac',
    hasCa: false
  });
  await expect(page.getByText('Self-hosted server connected', { exact: true })).toBeVisible();
  await expect(page.getByText('http://192.168.1.10:8080', { exact: true })).toBeVisible();
});

test('A failed local enrollment request keeps the form and can be retried', async (t) => {
  const page = await windowTest(t, { scenario: 'signed-out' });
  await openEnrollDialog(page);
  await page.getByLabel('Host enrollment code').fill(enrollCode('https://access.example.test'));
  await page.evaluate(() => window.__whaleReinHubMock.failNextEnroll());
  await button(page, 'Connect and verify').click();
  await expect(page.getByRole('dialog').getByRole('alert')).toContainText(
    'did not accept the enrollment request'
  );
  await expect(button(page, 'Connect and verify')).toBeEnabled();
  await button(page, 'Connect and verify').click();
  await expect(page.getByText('Self-hosted server connected', { exact: true })).toBeVisible();
});

test('Enrollment verdicts always describe the code currently in the field', async (t) => {
  const page = await windowTest(t, { scenario: 'signed-out' });
  await openEnrollDialog(page);
  const codeInput = page.getByLabel('Host enrollment code');
  await codeInput.fill(enrollCode('https://access.example.test'));
  await expect(page.getByText(/Server recognized:/)).toBeVisible();
  await page.evaluate(() => window.__whaleReinHubMock.holdNextEnrollParse());
  await codeInput.fill(enrollCode('http://192.168.1.10:8080'));
  // While the replacement is being parsed, the previous verdict must not
  // enable the action or describe the old origin.
  await expect(button(page, 'Connect and verify')).toBeDisabled();
  await expect(page.getByText(/Server recognized:/)).toHaveCount(0);
  await page.evaluate(() => window.__whaleReinHubMock.releaseEnrollParse());
  await expect(page.getByText('Unencrypted HTTP connection', { exact: true })).toBeVisible();
  await expect(button(page, 'Connect anyway')).toBeEnabled();

  // An invalid replacement can never be submitted under the previous verdict.
  await page.evaluate(() => window.__whaleReinHubMock.holdNextEnrollParse());
  await codeInput.fill('not-an-enrollment-code');
  await expect(page.getByText(/This is not a valid enrollment code/)).toHaveCount(0);
  await expect(button(page, 'Connect and verify')).toBeDisabled();
  await page.evaluate(() => window.__whaleReinHubMock.releaseEnrollParse());
  await expect(page.getByText(/This is not a valid enrollment code/)).toBeVisible();
  await expect(button(page, 'Connect and verify')).toBeDisabled();
  assert.equal((await calls(page, 'enroll_standalone_server')).length, 0);
});

test('Enrollment cannot be dismissed while the server check is pending', async (t) => {
  const page = await windowTest(t, { scenario: 'signed-out' });
  const dialog = await openEnrollDialog(page);
  await page.getByLabel('Host enrollment code').fill(enrollCode('https://access.example.test'));
  await expect(page.getByText(/Server recognized:/)).toBeVisible();
  await page.evaluate(() => window.__whaleReinHubMock.holdNextEnroll());
  await button(page, 'Connect and verify').click();
  await expect(page.getByText('Checking the server')).toBeVisible();
  await expect(button(page, 'Cancel')).toBeDisabled();

  // Escape and the dialog's close control must honor the same busy state as the
  // disabled Cancel button: dismissing mid-check would discard the result and
  // let a late response land in a reopened form.
  await page.mouse.click(4, 4);
  await page.waitForTimeout(250);
  await expect(dialog).toBeVisible();
  await page.keyboard.press('Escape');
  await page.waitForTimeout(250);
  await expect(dialog).toBeVisible();
  await dialog.getByRole('button', { name: 'Close' }).click();
  await page.waitForTimeout(250);
  await expect(dialog).toBeVisible();
  await dialog.getByRole('button', { name: 'Close' }).focus();
  await page.keyboard.press('Enter');
  await page.waitForTimeout(250);
  await expect(dialog).toBeVisible();
  await expect(page.getByText('Checking the server')).toBeVisible();

  await page.evaluate(() => window.__whaleReinHubMock.releaseEnroll());
  await expect(page.getByText('Self-hosted server connected', { exact: true })).toBeVisible();
  await expect(dialog).toBeVisible();
});

test('Pairing window shows the server origin and copies the invite link', async (t) => {
  const page = await windowTest(t, { route: '/pairing', scenario: 'standalone', pairing: 'link' });
  await expect(page.getByRole('img', { name: 'Pairing QR code' })).toBeVisible();
  await expect(page.getByText('https://access.example.test · no account required')).toBeVisible();
  await button(page, 'Copy invite link').click();
  await expect
    .poll(() => page.evaluate(() => navigator.clipboard.readText()))
    .toBe(
      'whalerein://pair?v=1&access=https%3A%2F%2Faccess.example.test&host=host-test-1&token=0123456789abcdef0123456789abcdef&exp=4102444800'
    );
  await page.evaluate(() => window.__whaleReinHubMock.finishPairingClaim());
  await expect(page.getByRole('region', { name: 'Pairing request from New phone' })).toBeVisible();
  await page.getByRole('button', { name: 'Approve', exact: true }).click();
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'paired');
});

test('Cloud and Standalone journeys stay isolated at the component boundary', async () => {
  const root = join(harness.packageRoot, 'src', 'components');
  const cloud = await readFile(join(root, 'CloudAccountSection.svelte'), 'utf8');
  for (const reference of [
    'parseStandaloneEnrollUri',
    'enrollStandaloneServer',
    'updateStandaloneDisplayName',
    'disconnectStandaloneServer',
    'legacyStandaloneRelay',
    'StandaloneServerSection',
    'StandaloneEnrollModal',
    'lib/standalone'
  ]) {
    assert.doesNotMatch(cloud, new RegExp(reference), `Cloud section imports ${reference}`);
  }
  for (const file of ['StandaloneServerSection.svelte', 'StandaloneEnrollModal.svelte']) {
    const source = await readFile(join(root, file), 'utf8');
    for (const reference of [
      'beginCloudSignIn',
      'signOutCloud',
      'accountEmail',
      'cloudEnvironment',
      'switchServiceMode',
      'CloudAccountSection'
    ]) {
      assert.doesNotMatch(source, new RegExp(reference), `${file} imports ${reference}`);
    }
  }
});

test('Standalone bridge projects enrollment results without exposing the token', async (t) => {
  const page = await fixturePage(t);
  await page.route('**/standalone-contract', (route) =>
    route.fulfill({ contentType: 'text/html', body: '' })
  );
  await page.goto(harness.baseURL + '/standalone-contract');
  const result = await page.evaluate(async (moduleUrl) => {
    const server = {
      mode: 'standalone',
      cloudEnvironment: 'production',
      allowEnvironmentSelection: false,
      accountEmail: null,
      standaloneRelay: null,
      legacyStandaloneRelay: false,
      standalone: {
        accessOrigin: 'https://access.example.test',
        displayName: 'Lab Mac',
        hostId: 'host-1',
        authorityId: 'standalone:host-1',
        caConfigured: true
      },
      hostName: 'Lab Mac',
      hostId: 'host-1',
      fingerprint: 'A4F29C0188E37B1D'
    };
    const replies = {
      parse_standalone_enroll_uri: {
        accessOrigin: 'https://access.example.test',
        hasToken: true,
        isInsecureHttp: false,
        isValid: true,
        // A buggy source must not surface the token through the projection.
        token: 'SHOULD_NOT_LEAK'
      },
      enroll_standalone_server: {
        steps: [
          { id: 'transport', status: 'ok', message: 'Reached access.example.test.' },
          { id: 'bogus', status: 'failed', message: 'ignored step' },
          { id: 'token', status: 'ok', message: 'token=SECRET123 was rejected' },
          { id: 'ws', status: 'skipped' }
        ],
        server
      },
      update_standalone_display_name: null,
      disconnect_standalone_server: null
    };
    const invocations = [];
    window.__TAURI_INTERNALS__ = {
      transformCallback() {
        return 1;
      },
      async invoke(command, args) {
        invocations.push([command, args]);
        return replies[command];
      }
    };
    const { bridge } = await import(moduleUrl);
    const parsed = await bridge.parseStandaloneEnrollUri(
      'whalerein://enroll?v=1&access=https%3A%2F%2Faccess.example.test&token=fixture'
    );
    replies.parse_standalone_enroll_uri = {
      accessOrigin: 'https://access.example.test/path',
      hasToken: true,
      isValid: true
    };
    const nonOrigin = await bridge.parseStandaloneEnrollUri('whalerein://enroll?v=1');
    const enrolled = await bridge.enrollStandaloneServer({
      enrollUri: 'whalerein://enroll?v=1&access=https%3A%2F%2Faccess.example.test&token=fixture',
      displayName: 'Lab Mac',
      caPem: '-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----'
    });
    await bridge.updateStandaloneDisplayName('Lab Mac 2');
    await bridge.disconnectStandaloneServer();
    return { parsed, nonOrigin, enrolled, invocations };
  }, '/' + harness.bridgeModule);

  assert.deepEqual(result.parsed, {
    accessOrigin: 'https://access.example.test',
    hasToken: true,
    isInsecureHttp: false,
    isValid: true
  });
  assert.equal(JSON.stringify(result.parsed).includes('SHOULD_NOT_LEAK'), false);
  assert.deepEqual(result.nonOrigin, {
    accessOrigin: '',
    hasToken: true,
    isInsecureHttp: false,
    isValid: false
  });
  assert.deepEqual(
    result.enrolled.steps.map((step) => step.id),
    ['transport', 'token', 'ws']
  );
  assert.equal(result.enrolled.steps[1].message, '[redacted credential] was rejected');
  assert.equal(result.enrolled.server.standalone.displayName, 'Lab Mac');
  assert.equal(result.enrolled.server.standalone.caConfigured, true);
  assert.deepEqual(result.invocations.slice(-4), [
    ['parse_standalone_enroll_uri', { raw: 'whalerein://enroll?v=1' }],
    [
      'enroll_standalone_server',
      {
        enrollUri: 'whalerein://enroll?v=1&access=https%3A%2F%2Faccess.example.test&token=fixture',
        displayName: 'Lab Mac',
        caPem: '-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----'
      }
    ],
    ['update_standalone_display_name', { name: 'Lab Mac 2' }],
    ['disconnect_standalone_server', {}]
  ]);
});

test('test_native_settings_narrow_theme_and_keyboard', async (t) => {
  for (const colorScheme of ['light', 'dark']) {
    const page = await windowTest(t, { scenario: 'standalone', owner: 'devices', colorScheme });
    await page.setViewportSize({ width: 390, height: 820 });
    const revoke = button(page, 'Revoke access for Work phone');
    await expect(revoke).toBeVisible();
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth), 390);
    assert.equal(
      await page.locator('html').evaluate((node) => getComputedStyle(node).colorScheme),
      colorScheme
    );
    await page.evaluate(() => window.__whaleReinHubMock.setNativeConfirmation(false));
    await revoke.focus();
    await page.keyboard.press('Enter');
    await waitForCall(page, 'confirm_native', {
      title: 'Revoke device access?',
      message: 'Work phone must pair again before it can reconnect.'
    });
    assert.equal((await calls(page, 'revoke_device')).length, 0);
    await expect(revoke).toBeFocused();
  }
});
