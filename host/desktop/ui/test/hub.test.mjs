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
  {
    route = '/settings',
    colorScheme = 'light',
    owner,
    scenario,
    debug,
    channel,
    pairing,
    pausedClock = false,
    viewport = { width: 520, height: 544 }
  } = {}
) {
  const page = await fixturePage(t, {
    colorScheme,
    viewport,
    permissions: ['clipboard-read', 'clipboard-write']
  });
  if (pausedClock) {
    // A paused clock makes settings polling deterministic: navigation and the
    // initial refresh run with timers paused, then the test advances the fake
    // clock by exact tick durations.
    await page.clock.install({ time: new Date('2027-01-02T00:00:00Z') });
    await page.clock.pauseAt(new Date('2027-01-02T00:00:00Z'));
  }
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

async function boxOf(locator) {
  return locator.evaluate((element) => {
    const rect = element.getBoundingClientRect();
    return {
      left: rect.left,
      top: rect.top,
      right: rect.right,
      bottom: rect.bottom,
      width: rect.width,
      height: rect.height
    };
  });
}

function assertBoxInside(inner, outer, label) {
  const slack = 0.5;
  assert.ok(
    inner.left >= outer.left - slack &&
      inner.right <= outer.right + slack &&
      inner.top >= outer.top - slack &&
      inner.bottom <= outer.bottom + slack,
    `${label} is not fully inside its bounds: ${JSON.stringify(inner)} vs ${JSON.stringify(outer)}`
  );
}

async function viewportBox(page) {
  return page.evaluate(() => ({
    left: 0,
    top: 0,
    right: window.innerWidth,
    bottom: window.innerHeight,
    width: window.innerWidth,
    height: window.innerHeight
  }));
}

async function dialogScrollState(page) {
  return page.evaluate(() => {
    const dialog = document.querySelector('[role="dialog"]');
    const active = document.activeElement;
    const scrollers = [dialog, ...dialog.querySelectorAll('*')].filter((element) => {
      const style = getComputedStyle(element);
      return (
        (style.overflowY === 'auto' || style.overflowY === 'scroll') &&
        element.scrollHeight > element.clientHeight + 1
      );
    });
    return {
      dialogScrollTop: dialog.scrollTop,
      dialogScrollHeight: dialog.scrollHeight,
      dialogClientHeight: dialog.clientHeight,
      scrollers: scrollers.map((element) => ({
        className: element.className,
        scrollTop: element.scrollTop
      })),
      activeTag: active?.tagName ?? '',
      activeText: (active?.textContent ?? '').trim().replace(/\s+/g, ' ').slice(0, 80),
      activeLabel: active?.getAttribute('aria-label') ?? ''
    };
  });
}

async function assertContextMenuInsideViewport(page, label) {
  const viewport = await viewportBox(page);
  const menu = page.locator('.wr-menu');
  await expect(menu).toBeVisible();
  const menuBox = await boxOf(menu);
  assertBoxInside(menuBox, viewport, `${label} context menu`);
  const items = page.getByRole('menuitem');
  const count = await items.count();
  assert.ok(count >= 2, `${label} context menu should expose both items`);
  for (let index = 0; index < count; index += 1) {
    const item = items.nth(index);
    const itemBox = await boxOf(item);
    assertBoxInside(itemBox, viewport, `${label} context menu item ${index}`);
    assertBoxInside(itemBox, menuBox, `${label} context menu item ${index} inside menu`);
  }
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

// Native-bridge fixture: model the Tauri runtime with a scripted IPC double so
// UI tests can exercise failures the browser mock cannot express — a backend
// action rejection while every read stays healthy, an outage whose recovery
// returns an identical snapshot, and re-enrollment while another window stays
// mounted. The script runs before the app module so `bridge.ts` selects the
// real native bridge (`bridge.native.ts`) instead of the browser mock.
function nativeIpcDouble(config) {
  const state = {
    calls: [],
    listeners: {},
    settings: config.settings,
    signIn: config.signIn,
    owner: config.owner,
    controls: config.controls,
    failReads: false,
    failToggle: false,
    failDevice: false,
    failBegin: config.failBegin === true,
    failApply: false,
    readError: config.readError,
    toggleError: config.toggleError,
    deviceError: config.deviceError,
    beginError: config.beginError,
    applyError: config.applyError,
    pairingActive: false
  };
  let nextId = 1;
  window.__nativeIpc = state;
  state.fireState = () => {
    for (const callback of Object.values(state.listeners)) callback({ event: 'hub-state-changed' });
  };
  const clone = (value) => JSON.parse(JSON.stringify(value));
  window.__TAURI_INTERNALS__ = {
    transformCallback(callback) {
      const id = nextId++;
      state.listeners[id] = callback;
      return id;
    },
    async invoke(command, args) {
      state.calls.push({ command, args });
      if (command === 'plugin:event|listen') return 1;
      if (command === 'plugin:event|unlisten') return undefined;
      switch (command) {
        case 'service_settings':
          if (state.failReads) throw new Error(state.readError);
          return clone(state.settings);
        case 'sign_in_status':
          if (state.failReads) throw new Error(state.readError);
          return clone(state.signIn);
        case 'owner_snapshot':
          if (state.failReads) throw new Error(state.readError);
          return clone(state.owner);
        case 'runtime_snapshot':
          if (state.failReads) throw new Error(state.readError);
          return clone(state.owner.runtime);
        case 'diagnostics_endpoint':
          if (state.failReads) throw new Error(state.readError);
          return { endpoint: '127.0.0.1:39471' };
        case 'list_sources':
          if (state.failReads) throw new Error(state.readError);
          return clone(state.controls);
        case 'confirm_native':
          return true;
        case 'disconnect_device':
          if (state.failReads || state.failDevice) throw new Error(state.deviceError);
          state.owner.clients = state.owner.clients.filter((c) => c.device_id !== args.deviceId);
          state.owner.paired_devices = state.owner.paired_devices.map((d) =>
            d.device_id === args.deviceId ? { ...d, connected: false } : d
          );
          return undefined;
        case 'revoke_device':
          if (state.failReads || state.failDevice) throw new Error(state.deviceError);
          state.owner.clients = state.owner.clients.filter((c) => c.device_id !== args.deviceId);
          state.owner.paired_devices = state.owner.paired_devices.map((d) =>
            d.device_id === args.deviceId ? { ...d, revoked: true, connected: false } : d
          );
          return undefined;
        case 'set_source_remote_enabled':
          if (state.failToggle) throw new Error(state.toggleError);
          return clone(state.controls);
        case 'apply_dsh_app_server':
        case 'apply_opencode_app_server':
          if (state.failApply) throw new Error(state.applyError);
          return { sources: clone(state.controls), restartRequired: false };
        case 'begin_standalone_pairing':
          if (state.failBegin) throw new Error(state.beginError);
          state.pairingActive = true;
          return {
            invitation:
              'whalerein://pair?v=1&access=https%3A%2F%2Faccess.example.test&host=host-test-1&token=0123456789abcdef0123456789abcdef&exp=4102444800&fp=4F2A9C1D77B03E58',
            fingerprint: '4F2A9C1D77B03E58',
            expiresAtUnixMs: Date.now() + 600000
          };
        case 'pairing_status':
          if (state.failReads) throw new Error(state.readError);
          return state.pairingActive
            ? { state: 'waiting', detail: null }
            : { state: 'idle', detail: null };
        case 'open_advanced_window':
        case 'cancel_standalone_pairing':
        case 'close_window':
          return undefined;
        default:
          return undefined;
      }
    }
  };
}

const NATIVE_STARTED_AT = Date.now() - 125000;

function nativeRuntime(sources, cloudState = 'ready') {
  return {
    schema_version: 2,
    generated_at_unix_ms: Date.now(),
    started_at_unix_ms: NATIVE_STARTED_AT,
    build: {
      name: 'whalerein-hub',
      version: '0.1.0',
      target: 'aarch64-macos',
      profile: 'debug',
      git_commit: 'deadbeef'
    },
    cloud: {
      state: cloudState,
      authority: 'cloud:x',
      reconnects: 0,
      last_ready_unix_ms: NATIVE_STARTED_AT,
      last_error: null
    },
    sources,
    channels: [],
    watches: [],
    recent_errors: []
  };
}

function nativeAttachedSource(product, name) {
  return {
    product,
    name,
    state: 'attached',
    channels: 1,
    watches: 0,
    last_attached_unix_ms: NATIVE_STARTED_AT,
    last_error: null
  };
}

const NATIVE_SERVICE_FIELDS = {
  buildChannel: 'prod',
  cloudEnvironment: 'production',
  allowEnvironmentSelection: false,
  standaloneRelay: null,
  legacyStandaloneRelay: false,
  hostName: 'Studio Mac',
  hostId: 'host-test-1',
  fingerprint: 'A4F29C0188E37B1D'
};

const NATIVE_BOUND_SERVER = {
  accessOrigin: 'https://access.example.test',
  displayName: 'Studio Mac',
  hostId: 'host-test-1',
  authorityId: 'auth-1',
  caConfigured: false
};

const NATIVE_LOCAL_SERVICE_ERROR =
  'WhaleRein Hub could not reach its local service at /Users/example/.whalerein/hub.sock (token=abc123).';

function nativeSourceControl(overrides = {}) {
  return {
    id: 'dsh_web',
    product: 'dsh',
    label: 'DSH · web',
    status: 'ready',
    remoteEnabled: true,
    canToggle: true,
    detail: null,
    agentId: 'agent-1',
    profile: 'default',
    clients: 0,
    conflict: false,
    appServer: null,
    ...overrides
  };
}

async function nativeWindowTest(t, { config, route = '/settings' }) {
  const page = await fixturePage(t, {
    viewport: { width: 520, height: 544 },
    permissions: ['clipboard-read', 'clipboard-write']
  });
  const html = await (await fetch(`${harness.baseURL}/`)).text();
  const injected = html.replace(
    '<head>',
    `<head><script>(${nativeIpcDouble.toString()})(${JSON.stringify(config)});</script>`
  );
  await page.route('**/*', async (routeRequest) => {
    if (routeRequest.request().resourceType() === 'document') {
      await routeRequest.fulfill({ status: 200, contentType: 'text/html', body: injected });
    } else {
      await routeRequest.continue();
    }
  });
  await page.goto(`${harness.baseURL}/#${route}`);
  return page;
}

function nativeCalls(page, name) {
  return page.evaluate(
    (command) => window.__nativeIpc.calls.filter((call) => call.command === command),
    name
  );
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

test('Standalone Settings shows the enrolled server name, origin and devices', async (t) => {
  const configured = await windowTest(t, { scenario: 'standalone', owner: 'devices' });
  await expect(configured.getByRole('heading', { name: 'Self-hosted server' })).toBeVisible();
  // The enrolled server is the card's primary label and its origin the subtitle:
  // the generic "Self-hosted server" label and the fingerprint line are gone.
  await expect(configured.getByText('Studio Mac', { exact: true })).toBeVisible();
  await expect(configured.getByText('https://access.example.test', { exact: true })).toBeVisible();
  await expect(configured.getByText(/Fingerprint/)).toHaveCount(0);
  const pair = button(configured, 'Pair new device');
  await expect(pair).toBeEnabled();
  await expect(
    configured.getByRole('region', { name: 'Devices' }).getByText('Work phone')
  ).toBeVisible();
  // Zero-confirmation pairing never queues an owner-side approval card.
  await configured.evaluate(() => window.__whaleReinHubMock.finishPairingClaim());
  await expect(configured.getByText('Pairing requests', { exact: true })).toHaveCount(0);
  await expect(configured.getByRole('button', { name: 'Approve', exact: true })).toHaveCount(0);
  // Pairing opens the dedicated window last: the route changes away from Settings.
  await pair.click();
  await waitForCall(configured, 'open_pairing_window', null);

  const unset = await windowTest(t, { scenario: 'standalone-unset' });
  await expect(unset.getByText('No self-hosted server connected', { exact: true })).toBeVisible();
  await expect(button(unset, 'Pair new device')).toHaveCount(0);
  await button(unset, 'Connect server…').click();
  await expect(unset.getByRole('dialog')).toBeVisible();

  const failed = await windowTest(t, { scenario: 'standalone-error' });
  await expect(failed.getByText('Studio Mac', { exact: true })).toBeVisible();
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
  // The owner snapshot now carries the runtime projection, so a failed runtime
  // read is observed through that single consolidated command.
  assert.equal((await calls(page, 'owner_snapshot')).length > 0, true);
  assert.equal((await calls(page, 'runtime_snapshot')).length, 0);
});

// Settings polls while its window stays open. These tests hold the clock and
// the source read still so the call counts per tick and the in-flight overlap
// are deterministic instead of racing real 2 s timers.
async function pausedSettings(t, options = {}) {
  const page = await windowTest(t, { ...options, pausedClock: true });
  // Flush the initial mount reads without reaching the first 2 s poll boundary.
  await page.clock.runFor(1000);
  return page;
}

test('BP-039 Settings derives runtime from the owner snapshot with no redundant runtime read', async (t) => {
  const page = await pausedSettings(t, { scenario: 'cloud', owner: 'devices' });
  await expect(page.locator('li.agent').first()).toBeVisible();
  await expect(page.locator('footer')).toContainText('v0.1.0');
  await page.evaluate(() => window.__whaleReinHubMock.resetCalls());
  await page.clock.runFor(2000);
  assert.equal(
    (await calls(page, 'runtime_snapshot')).length,
    0,
    'one poll tick must not issue a second runtime projection'
  );
  assert.equal((await calls(page, 'owner_snapshot')).length, 1);
  assert.equal((await calls(page, 'list_sources')).length, 1);
  assert.equal((await calls(page, 'sign_in_status')).length, 1);
  assert.equal((await calls(page, 'service_settings')).length, 1);
  // The owner snapshot's runtime keeps the canonical status/version projection.
  await expect(page.locator('footer')).toContainText('v0.1.0');
  await expect(page.locator('li.agent').first()).toBeVisible();
});

test('BP-039 Settings coalesces ticks during a held source read and applies the latest result', async (t) => {
  const page = await pausedSettings(t, { scenario: 'cloud', owner: 'devices' });
  await expect(page.locator('li.agent').first()).toBeVisible();
  await page.evaluate(() => window.__whaleReinHubMock.resetCalls());
  await page.evaluate(() => window.__whaleReinHubMock.holdNextListSources());
  await page.clock.runFor(2000);
  await expect.poll(async () => (await calls(page, 'list_sources')).length).toBe(1);
  assert.equal((await calls(page, 'owner_snapshot')).length, 1);
  // A new source appears while the first refresh is still waiting on discovery.
  await page.evaluate(() => window.__whaleReinHubMock.setExternalPresence(true, false));
  await page.clock.runFor(2000);
  assert.equal(
    (await calls(page, 'list_sources')).length,
    1,
    'a pending refresh must not start an overlapping source read'
  );
  assert.equal(
    (await calls(page, 'owner_snapshot')).length,
    1,
    'a pending refresh must not start an overlapping owner read'
  );
  assert.equal((await calls(page, 'runtime_snapshot')).length, 0);
  // Release the stale first response: one coalesced rerun must fetch the latest state.
  await page.evaluate(() => window.__whaleReinHubMock.releaseListSources());
  await page.clock.runFor(50);
  await expect.poll(async () => (await calls(page, 'list_sources')).length).toBe(2);
  assert.equal((await calls(page, 'owner_snapshot')).length, 2);
  assert.equal((await calls(page, 'runtime_snapshot')).length, 0);
  await expect(page.getByText('DSH · External profile')).toBeVisible();
});

test('BP-039 Settings skips interval polling while hidden and refreshes once when visible again', async (t) => {
  const page = await pausedSettings(t, { scenario: 'cloud', owner: 'devices' });
  await expect(page.locator('li.agent').first()).toBeVisible();
  await page.evaluate(() => window.__whaleReinHubMock.resetCalls());
  await page.evaluate(() => {
    Object.defineProperty(document, 'visibilityState', {
      configurable: true,
      get: () => 'hidden'
    });
    document.dispatchEvent(new Event('visibilitychange'));
  });
  await page.clock.runFor(6000);
  assert.equal((await calls(page, 'owner_snapshot')).length, 0);
  assert.equal((await calls(page, 'list_sources')).length, 0);
  assert.equal((await calls(page, 'runtime_snapshot')).length, 0);
  assert.equal((await calls(page, 'sign_in_status')).length, 0);
  assert.equal((await calls(page, 'service_settings')).length, 0);
  await page.evaluate(() => {
    Object.defineProperty(document, 'visibilityState', {
      configurable: true,
      get: () => 'visible'
    });
    document.dispatchEvent(new Event('visibilitychange'));
    // Returning to a window commonly fires focus right after visibilitychange;
    // the pair is one catch-up refresh, not two overlapping chains.
    window.dispatchEvent(new Event('focus'));
  });
  await page.clock.runFor(1);
  assert.equal((await calls(page, 'owner_snapshot')).length, 1);
  assert.equal((await calls(page, 'list_sources')).length, 1);
  assert.equal((await calls(page, 'runtime_snapshot')).length, 0);
  assert.equal((await calls(page, 'sign_in_status')).length, 1);
  assert.equal((await calls(page, 'service_settings')).length, 1);
  // Polling resumes on the next 2 s boundary after the window is visible.
  await page.clock.runFor(1000);
  assert.equal((await calls(page, 'owner_snapshot')).length, 2);
  assert.equal((await calls(page, 'list_sources')).length, 2);
  assert.equal((await calls(page, 'runtime_snapshot')).length, 0);
  // A later focus while visible still refreshes once on its own.
  await page.evaluate(() => window.dispatchEvent(new Event('focus')));
  await page.clock.runFor(1);
  assert.equal((await calls(page, 'owner_snapshot')).length, 3);
  assert.equal((await calls(page, 'list_sources')).length, 3);
  assert.equal((await calls(page, 'runtime_snapshot')).length, 0);
});

test('AC-16 Hub source contains no WebView alert dialog or custom appearance control', async () => {
  const sourceRoot = join(harness.packageRoot, 'src');
  const files = await readdir(sourceRoot, { recursive: true });
  for (const file of files.filter((path) => path.endsWith('.svelte'))) {
    const source = await readFile(join(sourceRoot, file), 'utf8');
    assert.doesNotMatch(source, /AlertDialog|WindowHeader|ThemeButton/, file);
  }
});

test('AC-19 Closing the pairing window cancels the invitation without a confirmation', async (t) => {
  const page = await windowTest(t, { route: '/pairing', scenario: 'standalone' });
  await expect(page.getByRole('img', { name: 'Pairing QR code' })).toBeVisible();
  // Escape is a direct close: no "Cancel pairing?" native confirmation, and the
  // open window's invitation is invalidated before the window goes away.
  await page.keyboard.press('Escape');
  await expect.poll(async () => (await calls(page, 'cancel_standalone_pairing')).length).toBe(1);
  await waitForCall(page, 'close_window', { label: 'pairing' });
  assert.equal((await calls(page, 'confirm_native')).length, 0);
  await expect(page.getByText('This window is closed')).toBeVisible();
});

test('Pairing window asks for a self-hosted server before minting an invitation', async (t) => {
  const page = await windowTest(t, { route: '/pairing', scenario: 'standalone-unset' });
  await expect(page.getByText("Standalone pairing couldn't start", { exact: true })).toBeVisible();
  await expect(page.getByText(/not connected to a self-hosted server/)).toBeVisible();
  await expect(page.getByRole('img', { name: 'Pairing QR code' })).toHaveCount(0);
  // The backend sentence already names the fix. A second hard-coded "connect a
  // self-hosted server in Settings" paragraph duplicated it with different
  // wording ("then try again" vs "create a new invitation").
  await expect(page.getByText(/Connect this Hub to a self-hosted server/)).toHaveCount(0);
  await expect(page.getByText(/create a new invitation/)).toHaveCount(0);
  // Retrying cannot bind an unbound Hub; the error view used to be a dead-end
  // loop of the same failure. Offer the real fix instead.
  await expect(button(page, 'Try again')).toHaveCount(0);
  const openAdvanced = button(page, 'Open Advanced settings');
  await expect(openAdvanced).toBeVisible();
  assert.equal((await calls(page, 'pairing_status')).length, 0);
  assert.equal((await calls(page, 'begin_standalone_pairing')).length, 1);
  await openAdvanced.click();
  await waitForCall(page, 'open_advanced_window', null);
});

test('AC-19 Codex appears as a standard agent row with a remote-control switch', async (t) => {
  const page = await windowTest(t, { scenario: 'codex-local' });
  const row = page.locator('li.agent[data-agent-id="codex-local"]');
  await expect(row).toBeVisible();
  const toggle = row.getByRole('switch', { name: 'Remote control for Codex · Local' });
  await expect(toggle).toBeVisible();
  await expect(toggle).not.toBeChecked();
  await expect(row.getByRole('button', { name: 'Connect Codex' })).toHaveCount(0);
  await expect(page.getByText('Connect Codex')).toHaveCount(0);
  await toggle.click();
  await waitForCall(page, 'set_source_remote_enabled', { id: 'codex-local', enabled: true });
  await expect(toggle).toBeChecked();
});

test('AC-24 Agent context menu copies the existing Agent ID without enabling Forget', async (t) => {
  const page = await windowTest(t, { scenario: 'cloud', owner: 'devices' });
  const row = page.locator('li.agent').filter({ hasText: 'DSH · web' });
  await row.getByText('DSH · web').click({ button: 'right' });
  const copy = page.getByRole('menuitem', { name: 'Copy Agent ID' });
  await expect(copy).toBeVisible();
  await assertContextMenuInsideViewport(page, '520px');
  await expect(page.getByRole('menuitem', { name: 'Forget Agent…' })).toHaveAttribute(
    'aria-disabled',
    'true'
  );
  await copy.click();
  assert.ok(await page.evaluate(() => navigator.clipboard.readText()));
});

test('Agent context menu stays inside the viewport at 520 and 360 widths', async (t) => {
  for (const width of [520, 360]) {
    const page = await windowTest(t, {
      scenario: 'cloud',
      owner: 'devices',
      viewport: { width, height: 580 }
    });
    const row = page.locator('li.agent').filter({ hasText: 'DSH · web' });
    // Right-click the middle of the row, the same gesture as the context-menu
    // snapshot, so the floating layer starts well right of the window's center.
    await row.click({ button: 'right' });
    await expect(page.getByRole('menuitem', { name: 'Copy Agent ID' })).toBeVisible();
    await assertContextMenuInsideViewport(page, `${width}px`);
    await page.keyboard.press('Escape');
    await expect(page.getByRole('menuitem')).toHaveCount(0);
  }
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

test('Plugin-backed agents offer reinstall and uninstall in expanded details and context menu', async (t) => {
  const page = await windowTest(t, { scenario: 'dsh-ready' });
  const dshRow = page.locator('li.agent').filter({ hasText: 'DSH · web' });
  const codexRow = page.locator('li.agent').filter({ hasText: 'Codex' }).first();

  // Codex does not manage a plugin, so expanded details do not show plugin actions.
  await codexRow.locator('button.agent-disclosure').click();
  await expect(codexRow.locator('.agent-details')).toBeVisible();
  await expect(codexRow.getByRole('button', { name: /Reinstall/i })).toHaveCount(0);
  await expect(codexRow.getByRole('button', { name: /Uninstall/i })).toHaveCount(0);

  // DSH shows Reinstall and Uninstall in expanded details.
  await dshRow.locator('button.agent-disclosure').click();
  await expect(dshRow.locator('.agent-details')).toBeVisible();
  const reinstallBtn = dshRow.getByRole('button', { name: /Reinstall DSH plugin/i });
  const uninstallBtn = dshRow.getByRole('button', { name: /Uninstall DSH plugin/i });
  await expect(reinstallBtn).toBeVisible();
  await expect(uninstallBtn).toBeVisible();

  // Reinstall invokes reinstall_app_server and transitions to restart state.
  await reinstallBtn.click();
  await waitForCall(page, 'reinstall_app_server', { product: 'dsh', id: 'dsh_3080' });
  await expect(dshRow).toContainText('Restart this DSH profile');

  // Context menu also offers Uninstall plugin…, gated by native confirmation.
  await dshRow.getByText('DSH · web').click({ button: 'right' });
  const uninstallMenu = page.getByRole('menuitem', { name: 'Uninstall plugin…' });
  await expect(uninstallMenu).toBeVisible();
  await uninstallMenu.click();
  await waitForCall(page, 'confirm_native', {
    title: 'Uninstall DSH plugin?',
    message:
      'This removes the WhaleRein plugin from DSH · web and turns off remote control for this profile.'
  });
  await waitForCall(page, 'uninstall_app_server', { product: 'dsh', id: 'dsh_3080' });
  await expect(dshRow.getByRole('button', { name: /Install DSH App Server/i })).toBeVisible();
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

test('OpenCode App Server installs from the setup row with product-named copy', async (t) => {
  const page = await windowTest(t, { scenario: 'opencode-installable' });
  const row = page.locator('li.agent[data-agent-id="opencode_setup"]');
  await expect(row).toBeVisible();
  await expect(row.getByRole('img', { name: 'OpenCode' })).toBeVisible();
  await expect(row).toContainText('Plugin not installed');
  const install = row.getByRole('button', { name: 'Install OpenCode App Server for OpenCode' });
  await expect(install).toBeVisible();
  await expect(row.getByRole('switch')).toHaveCount(0);

  await install.click();
  await waitForCall(page, 'apply_opencode_app_server', { id: 'opencode_setup' });
  await expect(row).toContainText('Restart this OpenCode profile');
  await expect(row).toContainText(
    'Quit and reopen OpenCode to finish setup. Restarting WhaleRein Hub is not enough.'
  );
  await expect(
    page.getByText('Quit and reopen OpenCode to finish setup.', { exact: true })
  ).toBeVisible();
  await expect(row).not.toContainText('DSH');
});

test('OpenCode App Server update, ready, unsupported and missing-binary rows stay product-named', async (t) => {
  const update = await windowTest(t, { scenario: 'opencode-update' });
  const updateRow = update.locator('li.agent[data-agent-id="opencode_whalerein"]');
  await expect(updateRow).toContainText('Plugin update required');
  const updateButton = updateRow.getByRole('button', {
    name: 'Update OpenCode App Server for OpenCode · whalerein'
  });
  await expect(updateButton).toBeVisible();
  await updateButton.click();
  await waitForCall(update, 'apply_opencode_app_server', { id: 'opencode_whalerein' });
  await expect(updateRow).toContainText('Restart this OpenCode profile');

  const ready = await windowTest(t, { scenario: 'opencode-ready' });
  const readyRow = ready.locator('li.agent[data-agent-id="opencode_whalerein"]');
  const toggle = readyRow.getByRole('switch', {
    name: 'Remote control for OpenCode · whalerein'
  });
  await expect(toggle).toBeChecked();
  await toggle.click();
  await waitForCall(ready, 'set_source_remote_enabled', {
    id: 'opencode_whalerein',
    enabled: false
  });

  const unsupported = await windowTest(t, { scenario: 'opencode-unsupported' });
  const unsupportedRow = unsupported.locator('li.agent[data-agent-id="opencode_setup"]');
  await expect(unsupportedRow).toContainText('OpenCode is not supported on this device.');
  await expect(unsupportedRow.getByRole('switch')).toBeDisabled();
  await expect(unsupportedRow.getByRole('button', { name: /App Server/ })).toHaveCount(0);

  const missing = await windowTest(t, { scenario: 'opencode-not-installed' });
  const missingRow = missing.locator('li.agent[data-agent-id="opencode_setup"]');
  await expect(missingRow).toContainText('OpenCode is not installed on this device.');
});

test('ACP rows show the Antigravity mark only for Antigravity agents', async (t) => {
  const antigravity = await windowTest(t, { scenario: 'acp-ready' });
  const antigravityRow = antigravity.locator('li.agent[data-agent-id="acp_antigravity"]');
  await expect(antigravityRow.getByRole('img', { name: 'Antigravity' })).toBeVisible();
  const toggle = antigravityRow.getByRole('switch', {
    name: 'Remote control for Antigravity'
  });
  await expect(toggle).toBeChecked();
  await toggle.click();
  await waitForCall(antigravity, 'set_source_remote_enabled', {
    id: 'acp_antigravity',
    enabled: false
  });

  const off = await windowTest(t, { scenario: 'acp-off' });
  const offRow = off.locator('li.agent[data-agent-id="acp_antigravity"]');
  await expect(offRow.getByRole('img', { name: 'Antigravity' })).toBeVisible();
  await expect(
    offRow.getByRole('switch', { name: 'Remote control for Antigravity' })
  ).not.toBeChecked();
  await expect(offRow.getByRole('button', { name: /App Server/ })).toHaveCount(0);

  // Custom ACP agents share the `acp` product key but must not wear the
  // first-class Antigravity mark.
  const custom = await windowTest(t, { scenario: 'acp-custom' });
  const customRow = custom.locator('li.agent[data-agent-id="acp_gemini"]');
  await expect(customRow.getByRole('img', { name: 'ACP' })).toBeVisible();
  await expect(customRow.getByRole('img', { name: 'Antigravity' })).toHaveCount(0);
  await expect(
    customRow.getByRole('switch', { name: 'Remote control for Gemini CLI' })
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

test('Pairing auto-approves the device that finishes the active invitation', async (t) => {
  const page = await windowTest(t, { route: '/pairing', scenario: 'standalone' });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  // Zero-confirmation pairing never asks the Hub owner to approve a device.
  await expect(button(page, 'Approve')).toHaveCount(0);
  await expect(page.getByText('Pairing requests', { exact: true })).toHaveCount(0);
  await page.evaluate(() => window.__whaleReinHubMock.finishPairingClaim());
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'paired', { timeout: 4000 });
  await expect(page.getByRole('heading', { name: 'Paired with New phone' })).toBeVisible();
  assert.equal((await calls(page, 'confirm_native')).length, 0);
  // The success view closes the window by itself: the owner never dismisses it.
  await expect(page.getByText('This window is closed')).toBeVisible({ timeout: 4000 });
});

test('Pairing window keeps a single focus and no legacy approval surfaces', async (t) => {
  const page = await windowTest(t, { route: '/pairing', scenario: 'standalone' });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  // The compact window is designed for a fixed 420x480 frame.
  await page.setViewportSize({ width: 420, height: 480 });
  await expect(page.getByText('Scan with WhaleRein', { exact: true })).toBeVisible();
  await expect(page.getByRole('img', { name: 'Pairing QR code' })).toBeVisible();
  await expect(page.getByText(/^Expires in \d+:\d{2}$/)).toBeVisible();
  await expect(button(page, 'Copy link')).toBeVisible();
  await expect(page.getByText('https://access.example.test', { exact: true })).toBeVisible();
  // Removed surfaces: Hub identity fingerprint, the raw invitation URL box,
  // request cards, the pending badge and the hint paragraphs.
  await expect(page.getByText('Hub identity', { exact: true })).toHaveCount(0);
  await expect(page.getByText(/Fingerprint/)).toHaveCount(0);
  await expect(page.locator('code.invitation')).toHaveCount(0);
  await expect(page.getByText('Pairing requests', { exact: true })).toHaveCount(0);
  await expect(page.getByText('Pending', { exact: true })).toHaveCount(0);
  await expect(page.getByText(/Keep this window open/)).toHaveCount(0);
  assert.equal(
    await page.evaluate(() => {
      const main = document.querySelector('main');
      return main !== null && main.scrollHeight <= main.clientHeight + 1;
    }),
    true,
    'the compact pairing window must not scroll'
  );
});

test('Pairing window reports a terminal paired outcome the backend records after expiry', async (t) => {
  const page = await windowTest(t, { route: '/pairing', scenario: 'standalone' });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  await page.evaluate(() =>
    window.__whaleReinHubMock.setPairingState(
      'expired',
      'The invitation expired; create a new one.'
    )
  );
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'expired', { timeout: 4000 });
  // A committed pairing is terminal and outlives the invitation deadline, so
  // the backend can report paired after the window has already shown expired.
  await page.evaluate(() =>
    window.__whaleReinHubMock.setPairingState('paired', 'Paired with New phone.')
  );
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'paired', { timeout: 2000 });
  await expect(page.getByRole('heading', { name: 'Paired with New phone' })).toBeVisible();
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
  // A non-terminal state event on the expired invitation starts a slow read.
  await page.evaluate(() => window.__whaleReinHubMock.holdNextPairingStatus());
  const before = (await calls(page, 'pairing_status')).length;
  await page.evaluate(() =>
    window.__whaleReinHubMock.setPairingState(
      'expired',
      'The invitation expired; create a new one.'
    )
  );
  await expect.poll(async () => (await calls(page, 'pairing_status')).length).toBe(before + 1);
  // The paired outcome commits while that read still carries the stale expired state.
  await page.evaluate(() =>
    window.__whaleReinHubMock.setPairingState('paired', 'Paired with New phone.')
  );
  await page.evaluate(() => window.__whaleReinHubMock.releasePairingStatus());
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'paired', { timeout: 1500 });
  await expect(page.getByRole('heading', { name: 'Paired with New phone' })).toBeVisible();
  // The queued re-read is the read that observed the terminal outcome; the
  // stale in-flight response alone carried `expired`.
  assert.ok((await calls(page, 'pairing_status')).length > before + 1);
});

test('Pairing window keeps a new invitation when a stale status read reports expired', async (t) => {
  const page = await windowTest(t, { route: '/pairing', pairing: 'expired' });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'expired');
  // A state event on the expired invitation starts a status read carrying the
  // old expired state. Hold it open while the owner replaces the invitation.
  await page.evaluate(() => window.__whaleReinHubMock.holdNextPairingStatus());
  const before = (await calls(page, 'pairing_status')).length;
  await page.evaluate(() =>
    window.__whaleReinHubMock.setPairingState(
      'expired',
      'The invitation expired; create a new one.'
    )
  );
  await expect.poll(async () => (await calls(page, 'pairing_status')).length).toBe(before + 1);
  await button(page, 'Try again').click();
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  await expect(page.getByRole('img', { name: 'Pairing QR code' })).toBeVisible();
  // The replaced invitation's response must not hide the new invitation.
  await page.evaluate(() => window.__whaleReinHubMock.releasePairingStatus());
  await page.waitForTimeout(200);
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  await expect(page.getByRole('img', { name: 'Pairing QR code' })).toBeVisible();
  await expect(page.getByText('Invitation expired', { exact: true })).toHaveCount(0);
});

test('Pairing window ignores a replaced status read instead of applying it', async (t) => {
  const page = await windowTest(t, { route: '/pairing', scenario: 'loading', pairing: 'expired' });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'expired');
  // Hold a status read while the backend already reports waiting; the window
  // still shows the expired invitation that the owner is about to replace.
  await page.evaluate(() => window.__whaleReinHubMock.holdNextPairingStatus());
  const statusBefore = (await calls(page, 'pairing_status')).length;
  await page.evaluate(() => window.__whaleReinHubMock.setPairingState('waiting'));
  await expect
    .poll(async () => (await calls(page, 'pairing_status')).length)
    .toBe(statusBefore + 1);
  await button(page, 'Try again').click();
  // Release the replaced invitation's waiting response while the new
  // invitation is still being minted; it must not apply anywhere.
  await page.evaluate(() => window.__whaleReinHubMock.releasePairingStatus());
  await page.waitForTimeout(150);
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

test('Pairing window queues a re-read when a paired outcome lands during the first status read', async (t) => {
  const page = await windowTest(t, { route: '/pairing', scenario: 'loading' });
  await expect(page.getByText('Preparing pairing code…')).toBeVisible();
  await page.evaluate(() => window.__whaleReinHubMock.holdNextPairingStatus());
  // begin() mints the invitation before it starts its first status read.
  await expect.poll(async () => (await calls(page, 'pairing_status')).length).toBe(1);
  // The paired outcome commits while that first read is still in flight.
  await page.evaluate(() =>
    window.__whaleReinHubMock.setPairingState('paired', 'Paired with New phone.')
  );
  await page.evaluate(() => window.__whaleReinHubMock.releasePairingStatus());
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'paired', { timeout: 2000 });
  await expect(page.getByRole('heading', { name: 'Paired with New phone' })).toBeVisible();
});

test('Pairing window polls a new invitation while an earlier status read is still pending', async (t) => {
  const page = await windowTest(t, { route: '/pairing', pairing: 'expired' });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'expired');
  await page.evaluate(() => window.__whaleReinHubMock.holdNextPairingStatus());
  const statusBefore = (await calls(page, 'pairing_status')).length;
  await page.evaluate(() =>
    window.__whaleReinHubMock.setPairingState(
      'expired',
      'The invitation expired; create a new one.'
    )
  );
  await expect
    .poll(async () => (await calls(page, 'pairing_status')).length)
    .toBe(statusBefore + 1);
  // Replace the invitation while the earlier generation's status read hangs.
  await button(page, 'Try again').click();
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting', { timeout: 4000 });
  await expect(page.getByRole('img', { name: 'Pairing QR code' })).toBeVisible();
  const afterBegin = (await calls(page, 'pairing_status')).length;
  await expect
    .poll(async () => (await calls(page, 'pairing_status')).length, { timeout: 3000 })
    .toBeGreaterThan(afterBegin);
  // A later terminal event is still observed while the earlier read hangs.
  await page.evaluate(() =>
    window.__whaleReinHubMock.setPairingState('paired', 'Paired with New phone.')
  );
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'paired', { timeout: 4000 });
  // Releasing the earlier generation's stale response must not hide it.
  await page.evaluate(() => window.__whaleReinHubMock.releasePairingStatus());
  await page.waitForTimeout(200);
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'paired');
});

test('Pairing window stops polling for a terminal outcome', async (t) => {
  for (const outcome of ['paired', 'idle', 'error']) {
    const page = await windowTest(t, { route: '/pairing', pairing: outcome });
    await expect(page.locator('main')).toHaveAttribute('data-phase', outcome, { timeout: 4000 });
    const before = (await calls(page, 'pairing_status')).length;
    await page.waitForTimeout(2200);
    assert.equal(
      (await calls(page, 'pairing_status')).length,
      before,
      `a ${outcome} outcome must not keep polling`
    );
  }
});

test('Pairing window does not start polling when closing an expired invitation fails', async (t) => {
  const page = await windowTest(t, { route: '/pairing', pairing: 'expired' });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'expired');
  const statusBefore = (await calls(page, 'pairing_status')).length;
  await page.evaluate(() => window.__whaleReinHubMock.holdNextWindowClose(true));
  await page.keyboard.press('Escape');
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
  await page.keyboard.press('Escape');
  await expect(page.getByText('This window is closed')).toBeVisible();
});

test('Pairing window clears the cancelled invitation when closing fails', async (t) => {
  const page = await windowTest(t, { route: '/pairing', scenario: 'standalone' });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  await page.evaluate(() => window.__whaleReinHubMock.holdNextWindowClose(true));
  await page.keyboard.press('Escape');
  await waitForCall(page, 'cancel_standalone_pairing', null);
  await waitForCall(page, 'close_window', { label: 'pairing' });
  await page.evaluate(() => window.__whaleReinHubMock.releaseWindowClose());
  await expect(page.getByText('The window could not close', { exact: true })).toBeVisible();
  // The cancel committed on the Hub, so the window must not keep presenting the
  // cancelled invitation (or its QR) as live while the native close failed.
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'idle');
  await expect(page.getByRole('img', { name: 'Pairing QR code' })).toHaveCount(0);
  await expect(
    page.getByText('This invitation was cancelled. Create a new one to pair a device.')
  ).toBeVisible();
  // Because closing was reset on failure, closing the window manually still works.
  await page.keyboard.press('Escape');
  await expect(page.getByText('This window is closed')).toBeVisible();
});

test('A failed invitation cancel does not prevent the window from closing', async (t) => {
  const page = await windowTest(t, { route: '/pairing', scenario: 'standalone' });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  await expect(page.getByRole('img', { name: 'Pairing QR code' })).toBeVisible();
  await page.evaluate(() => window.__whaleReinHubMock.failNextPairingCancel());
  await page.keyboard.press('Escape');
  await waitForCall(page, 'cancel_standalone_pairing', null);
  await waitForCall(page, 'close_window', { label: 'pairing' });
  // The native close invalidates the invitation as well, so a failed cancel
  // must never strand an open window that still shows a dead QR code.
  await expect(page.getByText('This window is closed')).toBeVisible();
  assert.equal((await calls(page, 'confirm_native')).length, 0);
});

test('Pairing window applies no queued state after close and leaves no polling timer', async (t) => {
  const page = await windowTest(t, { route: '/pairing', scenario: 'standalone' });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  // A state event starts a status read and keeps it in flight across the close.
  await page.evaluate(() => window.__whaleReinHubMock.holdNextPairingStatus());
  const statusBefore = (await calls(page, 'pairing_status')).length;
  await page.evaluate(() => window.__whaleReinHubMock.setPairingState('waiting'));
  await expect
    .poll(async () => (await calls(page, 'pairing_status')).length)
    .toBe(statusBefore + 1);
  // The native close round trip is slow, so the webview is still mounted when
  // the close is requested.
  await page.evaluate(() => window.__whaleReinHubMock.holdNextWindowClose());
  await page.keyboard.press('Escape');
  await waitForCall(page, 'close_window', { label: 'pairing' });
  // A state event queued after close must start no read, and the cleared timer
  // must not poll either. The window keeps its current view while the native
  // close settles instead of flashing the idle notice before disappearing.
  await page.evaluate(() =>
    window.__whaleReinHubMock.setPairingState('paired', 'Paired with New phone.')
  );
  await page.waitForTimeout(1400);
  assert.equal((await calls(page, 'pairing_status')).length, statusBefore + 1);
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  // The read that started before the close settles stale; it applies nothing.
  await page.evaluate(() => window.__whaleReinHubMock.releasePairingStatus());
  await page.waitForTimeout(200);
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  await page.evaluate(() => window.__whaleReinHubMock.releaseWindowClose());
  await expect(page.getByText('This window is closed')).toBeVisible();
});

test('Pairing window polls correctly after it is closed and reopened', async (t) => {
  const page = await windowTest(t, { route: '/pairing', scenario: 'standalone' });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  await page.keyboard.press('Escape');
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
  const page = await fixturePage(t, {
    viewport: { width: 420, height: 480 },
    permissions: ['clipboard-read', 'clipboard-write']
  });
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
        return null;
      }
    };
  }, LONG_PAIRING_INVITATION);
  await page.goto(`${harness.baseURL}/#/pairing`);
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  assert.ok(LONG_PAIRING_INVITATION.length > 512);
  // The copyable link and the QR both carry the full invitation: nothing is
  // truncated between the bridge projection, the clipboard and the encoder.
  await button(page, 'Copy link').click();
  await expect
    .poll(() => page.evaluate(() => navigator.clipboard.readText()))
    .toBe(LONG_PAIRING_INVITATION);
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
    const unsupportedSource = {
      id: 'source-2',
      remoteEnabled: false,
      appServer: {
        state: 'unsupported',
        bundledVersion: '0.1.0',
        installedVersion: null,
        runningVersion: null,
        detail: 'OpenCode is not installed on this device.',
        repairable: false
      }
    };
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
      list_sources: [null, {}, source, unsupportedSource],
      apply_dsh_app_server: { sources: [source], restartRequired: true },
      apply_opencode_app_server: { sources: [source, unsupportedSource], restartRequired: true },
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
    let refreshes = 0;
    await bridge.onStateChanged(() => refreshes++);
    listeners[0]({});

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
    const opencodeSetup = await bridge.applyOpenCodeAppServer('source-2');
    const shared = await bridge.setSourceRemoteEnabled('source-1', true);
    const invitation = await bridge.beginStandalonePairing();
    const pairing = await bridge.pairingStatus();
    await bridge.disconnectDevice('device-1');
    await bridge.revokeDevice('device-1');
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
      opencodeSetup,
      shared,
      invitation,
      pairing,
      confirmed,
      exported,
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
    ['ready', 'unsupported']
  );
  assert.equal(result.sources[1].appServer.detail, 'OpenCode is not installed on this device.');
  assert.deepEqual(result.setup, { sources: result.sources.slice(0, 1), restartRequired: true });
  assert.deepEqual(result.opencodeSetup, { sources: result.sources, restartRequired: true });
  assert.deepEqual(result.shared, result.sources.slice(0, 1));
  assert.equal(result.invitation.invitation, 'fixtureid');
  assert.equal(result.pairing.state, 'waiting');
  assert.equal(result.confirmed, true);
  assert.equal(result.exported, true);
  assert.equal(result.refreshes, 1);
  assert.deepEqual(result.invocations.slice(-15), [
    ['disconnect_device', { deviceId: 'device-1' }],
    ['revoke_device', { deviceId: 'device-1' }],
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
  await button(page, 'Try again').click();
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  assert.equal((await calls(page, 'begin_standalone_pairing')).length, 2);
  await page.keyboard.press('Escape');
  await expect.poll(async () => (await calls(page, 'cancel_standalone_pairing')).length).toBe(1);
  await waitForCall(page, 'close_window', { label: 'pairing' });
  await expect(page.getByText('This window is closed')).toBeVisible();
  assert.equal((await calls(page, 'confirm_native')).length, 0);
});

test('Pairing shows a recoverable error when the Host loses connectivity', async (t) => {
  const page = await windowTest(t, { route: '/pairing', scenario: 'network-error' });
  await expect(page.getByText("Standalone pairing couldn't start", { exact: true })).toBeVisible();
  // The local service could not be reached. That is not a missing server
  // binding, so the old "connect a self-hosted server in Settings" remediation
  // was the wrong diagnosis. Retrying stays available and is the useful action.
  await expect(page.getByRole('alert')).toContainText('could not reach its local service');
  await expect(
    page.getByText(/local service did not answer\. Check that WhaleRein Hub is running/)
  ).toBeVisible();
  await expect(page.getByText(/self-hosted server/i)).toHaveCount(0);
  await expect(button(page, 'Try again')).toBeVisible();
  await page.evaluate(() => window.__whaleReinHubMock.setNetwork('ok'));
  await button(page, 'Try again').click();
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting');
  await page.evaluate(() => window.__whaleReinHubMock.setNetwork('error'));
  await expect(page.getByText('Pairing stopped', { exact: true })).toBeVisible({
    timeout: 4000
  });
  // Escape still closes the window when the local service is down; the cancel
  // is attempted first and the native close invalidates the invitation anyway.
  await page.keyboard.press('Escape');
  await waitForCall(page, 'cancel_standalone_pairing', null);
  await waitForCall(page, 'close_window', { label: 'pairing' });
  await expect(page.getByText('This window is closed')).toBeVisible();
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

test('Display names enforce the 64-byte UTF-8 limit and reject control characters', async (t) => {
  const page = await windowTest(t, { route: '/advanced', scenario: 'standalone' });
  const connection = page.getByRole('region', { name: 'Connection' });
  const name = page.getByLabel('Display name');
  const save = button(page, 'Save name');
  const emoji = '😀'.repeat(16); // 16 * 4 = 64 UTF-8 bytes

  // Rust enforces a 64-byte UTF-8 canonical limit shared with the peer directory.
  await name.fill(emoji);
  await expect(save).toBeEnabled();
  await save.click();
  await waitForCall(page, 'update_standalone_display_name', { name: emoji });
  await expect(connection).toContainText(emoji);

  // 17 emoji = 68 UTF-8 bytes > 64-byte limit.
  await name.fill('😀'.repeat(17));
  await expect(save).toBeDisabled();
  await expect(connection.getByRole('alert')).toContainText('64 bytes or fewer');

  // C1 controls are rejected by the backend; U+0085 is Unicode whitespace and
  // collapses exactly like Rust's split_whitespace normalization.
  await name.fill('A\u009fB');
  await expect(save).toBeDisabled();
  await expect(connection.getByRole('alert')).toContainText('64 bytes or fewer');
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
  await enrollName.fill('😀'.repeat(16));
  await expect(button(enroll, 'Connect and verify')).toBeEnabled();
  await enrollName.fill('😀'.repeat(17));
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
  await expect(pairing.getByText(/older relay address/)).toBeVisible();
  await expect(pairing.getByRole('button', { name: 'Try again' })).toHaveCount(0);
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

test('Self-hosted enrollment runs the three-step diagnostics and pairs the first device', async (t) => {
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
  await expect(page.getByText('Self-hosted server connected', { exact: true })).toBeVisible();
  // The success summary stays clean: the three diagnostic cards are collapsed
  // behind the expander instead of being dumped under the summary.
  const transport = page.locator('[data-step="transport"]');
  await expect(transport).toBeHidden();
  await page.getByText('Show diagnostics', { exact: true }).click();
  await expect(transport).toBeVisible();
  const diagnostics = page.getByRole('region', { name: 'Enrollment diagnostics' });
  for (const id of ['transport', 'token', 'ws']) {
    await expect(diagnostics.locator(`[data-step="${id}"]`)).toHaveAttribute('data-status', 'ok');
  }
  await expect(
    page.getByText('Reached access.example.test and trusted its certificate.')
  ).toBeVisible();
  await button(page, 'Pair a device').click();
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

test('The styled enrollment CA file control opens the certificate picker', async (t) => {
  const page = await windowTest(t, { scenario: 'signed-out' });
  await openEnrollDialog(page);
  await page.getByRole('button', { name: /Custom CA certificate/ }).click();
  const chooserPromise = page.waitForEvent('filechooser', { timeout: 2_000 });
  await button(page, 'Choose a file').click();
  const chooser = await chooserPromise;
  await chooser.setFiles({
    name: 'ca.pem',
    mimeType: 'application/x-pem-file',
    buffer: Buffer.from(CA_PEM)
  });
  await expect(page.getByText('Selected ca.pem')).toBeVisible();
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
  await expect(
    page
      .getByRole('dialog', { name: 'Connect a self-hosted server' })
      .getByText('http://192.168.1.10:8080', { exact: true })
  ).toBeVisible();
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
  // A rejected request moves focus to the error notice that explains it.
  await expect(page.locator('.enroll-error-notice')).toBeFocused();
  await expect(button(page, 'Connect and verify')).toBeEnabled();
  await button(page, 'Connect and verify').click();
  await expect(page.getByText('Self-hosted server connected', { exact: true })).toBeVisible();
});

async function assertDialogChromeAndActionsVisible(page, dialog, labels) {
  const viewport = await viewportBox(page);
  const dialogBox = await boxOf(dialog);
  assertBoxInside(dialogBox, viewport, 'enrollment dialog');
  const title = dialog.getByRole('heading', { name: 'Connect a self-hosted server' });
  assertBoxInside(await boxOf(title), dialogBox, 'dialog title');
  assertBoxInside(await boxOf(title), viewport, 'dialog title in viewport');
  const close = dialog.getByRole('button', { name: 'Close' });
  assertBoxInside(await boxOf(close), dialogBox, 'dialog Close');
  assertBoxInside(await boxOf(close), viewport, 'dialog Close in viewport');
  for (const label of labels) {
    const action = button(page, label);
    await expect(action, `${label} is visible`).toBeVisible();
    const actionBox = await boxOf(action);
    assertBoxInside(actionBox, dialogBox, `${label} inside dialog`);
    assertBoxInside(actionBox, viewport, `${label} in viewport`);
  }
}

test('Enrollment failures reveal the failed step and retry actions inside the dialog', async (t) => {
  const cases = [
    [
      'tls_fail',
      'transport',
      'The TLS certificate for access.example.test is not trusted by this computer.',
      'Import the self-signed CA certificate (PEM)'
    ],
    [
      'ws_fail',
      'ws',
      'rejected the WebSocket handshake',
      'forwards the Upgrade and Connection headers'
    ]
  ];
  for (const [outcome, stepId, message, hint] of cases) {
    const page = await windowTest(t, {
      scenario: 'signed-out',
      viewport: { width: 520, height: 580 }
    });
    await page.evaluate((value) => window.__whaleReinHubMock.setEnrollOutcome(value), outcome);
    const dialog = await openEnrollDialog(page);
    await dialog.getByLabel('Host enrollment code').fill(enrollCode('https://access.example.test'));
    await expect(dialog.getByText('Server recognized:')).toBeVisible();
    await button(page, 'Connect and verify').click();
    const failed = dialog.locator(`.enroll-step[data-step="${stepId}"]`);
    await expect(failed).toHaveAttribute('data-status', 'failed');
    await expect(failed).toContainText(message);
    await expect(failed).toContainText(hint);
    // The resolved failure moves focus off the submit control to the result
    // heading and scrolls the diagnostic into view inside the dialog.
    await expect(dialog.locator('.enroll-steps h3')).toBeFocused();
    const state = await dialogScrollState(page);
    assert.equal(state.activeTag, 'H3');
    assert.equal(state.activeText, 'Connection check');
    assert.ok(state.scrollers.length >= 1, 'the dialog body scrolls the result into view');
    assert.ok(
      state.scrollers.some((scroller) => scroller.scrollTop > 0),
      'the result was scrolled into view'
    );
    const dialogBox = await boxOf(dialog);
    const viewport = await viewportBox(page);
    const failedBox = await boxOf(failed);
    assertBoxInside(failedBox, dialogBox, `failed ${stepId} step inside dialog`);
    assertBoxInside(failedBox, viewport, `failed ${stepId} step in viewport`);
    for (const text of [message, hint]) {
      const line = failed.getByText(text);
      assertBoxInside(await boxOf(line), dialogBox, `failed ${stepId} explanation "${text}"`);
      assertBoxInside(
        await boxOf(line),
        viewport,
        `failed ${stepId} explanation "${text}" in viewport`
      );
    }
    await assertDialogChromeAndActionsVisible(page, dialog, ['Connect and verify', 'Cancel']);
  }
});

test('An insecure HTTP enrollment warning fits its actions inside the dialog', async (t) => {
  const page = await windowTest(t, {
    scenario: 'signed-out',
    viewport: { width: 520, height: 580 }
  });
  const dialog = await openEnrollDialog(page);
  await dialog.getByLabel('Host enrollment code').fill(enrollCode('http://192.168.1.20:8443'));
  await expect(dialog.getByText('Unencrypted HTTP connection')).toBeVisible();
  await expect(dialog.getByText(/not protected in transit/)).toBeVisible();
  await assertDialogChromeAndActionsVisible(page, dialog, ['Connect anyway', 'Cancel']);
  // The outer dialog must not overflow/clip; if taller system fonts (e.g.
  // Linux DejaVu/Liberation) trigger internal body scroll at 580px height, the
  // dialog must signpost it with `wr-dialog--scroll`.
  const overflow = await page.evaluate(() => {
    const node = document.querySelector('[role="dialog"]');
    return {
      dialog: node.scrollHeight - node.clientHeight,
      signposted: node.classList.contains('wr-dialog--scroll'),
      scrollers: [node, ...node.querySelectorAll('*')].filter((element) => {
        const style = getComputedStyle(element);
        return (
          (style.overflowY === 'auto' || style.overflowY === 'scroll') &&
          element.scrollHeight > element.clientHeight + 1
        );
      }).length
    };
  });
  assert.ok(overflow.dialog <= 1, `dialog overflows by ${overflow.dialog}px`);
  assert.ok(
    overflow.scrollers === 0 || overflow.signposted,
    'any internal dialog scroll container must be signposted with wr-dialog--scroll'
  );
});

test('A pasted CA validation error keeps the dialog header and fix actions in view', async (t) => {
  const page = await windowTest(t, {
    scenario: 'signed-out',
    viewport: { width: 520, height: 580 }
  });
  const dialog = await openEnrollDialog(page);
  await dialog.getByLabel('Host enrollment code').fill(enrollCode('https://access.example.test'));
  await expect(dialog.getByText('Server recognized:')).toBeVisible();
  await dialog.getByRole('button', { name: /Custom CA certificate/i }).click();
  await dialog.getByRole('button', { name: 'Paste PEM text' }).click();
  const caPem = dialog.getByLabel('CA certificate PEM');
  await caPem.fill('not-a-valid-pem');
  await button(page, 'Connect and verify').click();
  const caError = dialog.getByText(
    'The CA certificate must be PEM text that contains a certificate.'
  );
  await expect(caError).toBeVisible();
  // The invalid field takes focus and its section scrolls into view, instead
  // of leaving the scrolled dialog with its title and Close off-screen.
  await expect(caPem).toBeFocused();
  const dialogBox = await boxOf(dialog);
  const viewport = await viewportBox(page);
  assertBoxInside(await boxOf(caError), dialogBox, 'CA validation error inside dialog');
  assertBoxInside(await boxOf(caError), viewport, 'CA validation error in viewport');
  await assertDialogChromeAndActionsVisible(page, dialog, ['Connect and verify', 'Cancel']);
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
  const page = await windowTest(t, { route: '/pairing', scenario: 'standalone' });
  await expect(page.getByRole('img', { name: 'Pairing QR code' })).toBeVisible();
  await expect(page.getByText('https://access.example.test', { exact: true })).toBeVisible();
  await button(page, 'Copy link').click();
  await expect
    .poll(() => page.evaluate(() => navigator.clipboard.readText()))
    .toBe(
      'whalerein://pair?v=1&access=https%3A%2F%2Faccess.example.test&host=host-test-1&token=0123456789abcdef0123456789abcdef&exp=4102444800&fp=4F2A9C1D77B03E58'
    );
  // Inline feedback replaces the label instead of a toast.
  await expect(button(page, 'Copied')).toBeVisible();
  await page.evaluate(() => window.__whaleReinHubMock.finishPairingClaim());
  await expect(page.getByRole('heading', { name: 'Paired with New phone' })).toBeVisible({
    timeout: 4000
  });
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

// DUI-1: the first pairing_status read is part of the establishing flow, so a
// rejection there must produce the same recoverable error view as a failure in
// the polling loop instead of leaving "Preparing pairing code…" forever.
test('Pairing recovers when the first status read rejects and Try again reaches waiting', async (t) => {
  const page = await windowTest(t, { scenario: 'standalone' });
  await expect(page.getByRole('heading', { name: 'WhaleRein Hub' })).toBeVisible();
  await page.evaluate(() => {
    window.__whaleReinHubMock.failNextPairingStatus();
    window.location.hash = '#/pairing';
  });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'error', { timeout: 2000 });
  await expect(page.getByText('Pairing stopped', { exact: true })).toBeVisible();
  await expect(page.getByRole('alert')).toContainText('The local pairing service did not answer.');
  await expect(page.getByRole('img', { name: 'Pairing QR code' })).toHaveCount(0);
  assert.equal((await calls(page, 'pairing_status')).length, 1);
  await button(page, 'Try again').click();
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting', { timeout: 2000 });
  await expect(page.getByRole('img', { name: 'Pairing QR code' })).toBeVisible();
  assert.equal((await calls(page, 'pairing_status')).length, 2);
});

test('Pairing recovers when the native close fails while the invitation is starting', async (t) => {
  const page = await windowTest(t, { route: '/pairing', scenario: 'loading' });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'loading');
  await page.evaluate(() => window.__whaleReinHubMock.holdNextWindowClose(true));
  await page.keyboard.press('Escape');
  await waitForCall(page, 'close_window', { label: 'pairing' });
  await page.evaluate(() => window.__whaleReinHubMock.releaseWindowClose());
  await expect(page.getByText('The window could not close', { exact: true })).toBeVisible();
  // The in-flight begin was invalidated by the close attempt. Because the
  // window stayed open, it must mint/present a fresh invitation instead of
  // remaining stuck on Preparing pairing code… with no controls.
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting', { timeout: 4000 });
  await expect(page.getByRole('img', { name: 'Pairing QR code' })).toBeVisible();
});

// DUI-2: a failed initial service read on Advanced keeps the notice, but must
// offer a Retry that recovers as soon as the local service answers again.
test('Advanced retries a failed initial service read and recovers without a request storm', async (t) => {
  const page = await windowTest(t, { route: '/advanced', scenario: 'network-error' });
  await expect(page.getByRole('alert')).toContainText('could not reach its local service');
  const retry = button(page, 'Retry');
  await expect(retry).toBeVisible();
  await expect(retry).toBeEnabled();
  const readAttempts = (await calls(page, 'service_settings')).length;
  await page.waitForTimeout(1200);
  assert.equal(
    (await calls(page, 'service_settings')).length,
    readAttempts,
    'an initial failure must not spin an automatic retry loop'
  );
  await page.evaluate(() => window.__whaleReinHubMock.setNetwork('ok'));
  await retry.click();
  await expect(page.getByRole('alert')).toHaveCount(0);
  await expect(page.getByRole('heading', { name: 'Connection', exact: true })).toBeVisible();
  await expect(page.getByText('WhaleRein Cloud', { exact: true })).toBeVisible();
  const afterRecovery = (await calls(page, 'service_settings')).length;
  await page.waitForTimeout(1200);
  assert.equal(
    (await calls(page, 'service_settings')).length,
    afterRecovery,
    'recovery must not leave a retry timer running'
  );
});

// DUI-3: once the local service answers again and the rolled-back row is
// healthy, the row-level toggle error is stale and must clear with the global
// connectivity notice.
test('Agent toggle failure clears its row error after the service recovers', async (t) => {
  const page = await windowTest(t, { owner: 'devices', scenario: 'cloud' });
  const row = page.locator('li.agent').filter({ hasText: 'DSH · web' });
  const toggle = row.getByRole('switch');
  await expect(toggle).toBeChecked();
  await page.evaluate(() => window.__whaleReinHubMock.setNetwork('error'));
  await toggle.click();
  await waitForCall(page, 'set_source_remote_enabled', { id: 'dsh_3080', enabled: false });
  await expect(row.getByRole('alert')).toContainText('could not reach its local service');
  await expect(toggle).toBeChecked();
  await expect(page.getByRole('alert').first()).toBeVisible();
  await page.evaluate(() => window.__whaleReinHubMock.setNetwork('ok'));
  await expect(page.getByRole('alert')).toHaveCount(0, { timeout: 6000 });
  await expect(row.getByRole('alert')).toHaveCount(0);
  await expect(row).toContainText('Ready');
  await expect(toggle).toBeChecked();
});

// DUI-4: expanded details belong to the current Agent incarnation. A failure
// or a restart must refresh/clear them without collapsing the disclosure.
test('Expanded Agent details refetch after failure and a new incarnation', async (t) => {
  const page = await windowTest(t, { owner: 'devices', scenario: 'cloud' });
  const row = page.locator('li.agent').filter({ hasText: 'Codex · Studio Mac' });
  const disclosure = row.locator('button.agent-disclosure');
  const details = row.locator('.agent-details');
  await disclosure.click();
  await waitForCall(page, 'owner_agent_incarnation', { agentId: 'codex_studio' });
  await expect(details).toContainText('Connected');
  await expect(details).toContainText('Incarnation incarnat');
  await expect(details).toContainText('Local socket');
  assert.equal((await calls(page, 'owner_agent_incarnation')).length, 1);

  await page.evaluate(() =>
    window.__whaleReinHubMock.setAgentFailure('codex_studio', 'Wharf connection dropped.')
  );
  await expect(row).toContainText('Error', { timeout: 3000 });
  await expect(row).toContainText('Wharf connection dropped.');
  await expect(disclosure).toHaveAttribute('aria-expanded', 'true');
  await expect(details).toBeVisible();
  await expect(details).not.toContainText('Connected');
  await expect(details).not.toContainText('Incarnation');
  await expect(details).not.toContainText('Local socket');
  assert.equal((await calls(page, 'owner_agent_incarnation')).length, 1);

  await page.evaluate(() =>
    window.__whaleReinHubMock.restartAgent('codex_studio', {
      instanceId: 'inc-2222bbbb',
      endpoint: 'TCP 127.0.0.1:9000'
    })
  );
  await expect(row).toContainText('Ready', { timeout: 3000 });
  await expect(disclosure).toHaveAttribute('aria-expanded', 'true');
  await expect(details).toContainText('Incarnation inc-2222', { timeout: 3000 });
  await expect(details).toContainText('TCP [redacted endpoint]');
  await expect(details).not.toContainText('Incarnation incarnat');
  await expect(details).not.toContainText('Local socket');
  assert.equal((await calls(page, 'owner_agent_incarnation')).length, 2);
});

// BP-108: a rejection while every read stays healthy is a current backend
// refusal, not a stale connectivity error. The row error must survive the
// post-action refresh and later polls; only an observed read outage that
// recovers may clear it.
test('BP-108 a rejected toggle-off on a ready Agent keeps its row error across healthy polls', async (t) => {
  const page = await nativeWindowTest(t, {
    route: '/settings',
    config: {
      settings: {
        ...NATIVE_SERVICE_FIELDS,
        mode: 'cloud',
        accountEmail: 'operator@example.test',
        standalone: null
      },
      signIn: { state: 'signedIn', url: null, error: null },
      owner: {
        runtime: nativeRuntime([nativeAttachedSource('dsh', 'DSH · web')], 'ready'),
        clients: [],
        paired_devices: [],
        pairing_requests: []
      },
      controls: [nativeSourceControl()],
      readError: 'WhaleRein Hub could not reach its local service.',
      toggleError:
        'Wait for WhaleRein Hub to finish switching modes before changing remote control.',
      deviceError: NATIVE_LOCAL_SERVICE_ERROR
    }
  });
  const row = page.locator('li.agent').filter({ hasText: 'DSH · web' });
  const toggle = row.getByRole('switch');
  await expect(toggle).toBeChecked();
  await expect(row).toContainText('Ready');

  await page.evaluate(() => {
    window.__nativeIpc.failToggle = true;
  });
  await toggle.click();
  await expect(row.getByRole('alert')).toContainText(
    'Wait for WhaleRein Hub to finish switching modes before changing remote control.'
  );
  // The post-action refresh and two later 2-second polls all read successfully
  // and report the same ready row. None of them may erase the current refusal.
  const readsBefore = (await nativeCalls(page, 'list_sources')).length;
  await expect
    .poll(async () => (await nativeCalls(page, 'list_sources')).length, { timeout: 8000 })
    .toBeGreaterThanOrEqual(readsBefore + 2);
  await expect(toggle).toBeChecked();
  await expect(row).toContainText('Ready');
  await expect(row.getByRole('alert')).toHaveCount(1);
  await expect(row.getByRole('alert')).toContainText(
    'Wait for WhaleRein Hub to finish switching modes before changing remote control.'
  );
  assert.equal((await nativeCalls(page, 'set_source_remote_enabled')).length, 1);
});

test('BP-108 a rejected toggle-off during a read outage clears once the service recovers', async (t) => {
  const page = await nativeWindowTest(t, {
    route: '/settings',
    config: {
      settings: {
        ...NATIVE_SERVICE_FIELDS,
        mode: 'cloud',
        accountEmail: 'operator@example.test',
        standalone: null
      },
      signIn: { state: 'signedIn', url: null, error: null },
      owner: {
        runtime: nativeRuntime([nativeAttachedSource('dsh', 'DSH · web')], 'ready'),
        clients: [],
        paired_devices: [],
        pairing_requests: []
      },
      controls: [nativeSourceControl()],
      readError: 'WhaleRein Hub could not reach its local service.',
      toggleError: NATIVE_LOCAL_SERVICE_ERROR,
      deviceError: NATIVE_LOCAL_SERVICE_ERROR
    }
  });
  const row = page.locator('li.agent').filter({ hasText: 'DSH · web' });
  const toggle = row.getByRole('switch');
  await expect(toggle).toBeChecked();
  await expect(row).toContainText('Ready');

  await page.evaluate(() => {
    window.__nativeIpc.failReads = true;
    window.__nativeIpc.failToggle = true;
  });
  await toggle.click();
  // The action rejection is followed by a failing refresh read, which marks
  // the row error as outage-origin. The global connectivity notice appears.
  await expect(row.getByRole('alert')).toContainText('could not reach its local service');
  await expect(page.getByRole('button', { name: 'Retry', exact: true })).toBeVisible({
    timeout: 5000
  });
  assert.equal(await toggle.isChecked(), true);

  // Reads recover with the same ready row; the stale connectivity error clears.
  await page.evaluate(() => {
    window.__nativeIpc.failReads = false;
  });
  await expect(row.getByRole('alert')).toHaveCount(0, { timeout: 8000 });
  await expect(page.getByRole('button', { name: 'Retry', exact: true })).toHaveCount(0);
  await expect(row).toContainText('Ready');
  await expect(toggle).toBeChecked();
  // The backend still refuses a later toggle for a current reason: that new
  // healthy-read rejection must be kept, not mistaken for the recovered outage.
  await toggle.click();
  await expect(row.getByRole('alert')).toContainText('could not reach its local service');
  const readsAfter = (await nativeCalls(page, 'list_sources')).length;
  await expect
    .poll(async () => (await nativeCalls(page, 'list_sources')).length, { timeout: 8000 })
    .toBeGreaterThanOrEqual(readsAfter + 1);
  await expect(row.getByRole('alert')).toHaveCount(1);
});

test('BP-108 a rejected App Server repair while reads stay healthy keeps its row error', async (t) => {
  const repairRow = nativeSourceControl({
    id: 'dsh_work',
    label: 'DSH · Work',
    agentId: 'agent-2',
    appServer: {
      state: 'conflict',
      bundledVersion: '0.1.0',
      installedVersion: '0.1.0',
      runningVersion: null,
      detail: 'Both DSH support packages are set up. Repair this profile and restart DSH.',
      repairable: true
    }
  });
  const page = await nativeWindowTest(t, {
    route: '/settings',
    config: {
      settings: {
        ...NATIVE_SERVICE_FIELDS,
        mode: 'standalone',
        accountEmail: null,
        standalone: NATIVE_BOUND_SERVER
      },
      signIn: { state: 'idle', url: null, error: null },
      owner: {
        runtime: nativeRuntime([nativeAttachedSource('dsh', 'DSH · Work')], 'disabled'),
        clients: [],
        paired_devices: [],
        pairing_requests: []
      },
      controls: [repairRow],
      readError: 'WhaleRein Hub could not reach its local service.',
      toggleError: NATIVE_LOCAL_SERVICE_ERROR,
      deviceError: NATIVE_LOCAL_SERVICE_ERROR,
      applyError: 'This DSH profile cannot be repaired.'
    }
  });
  const row = page.locator('li.agent').filter({ hasText: 'DSH · Work' });
  const repair = row.getByRole('button', { name: 'Repair DSH App Server for DSH · Work' });
  await expect(repair).toBeVisible();
  await expect(row).toContainText('Plugin conflict');
  await page.evaluate(() => {
    window.__nativeIpc.failApply = true;
  });
  await repair.click();
  await expect(row.getByRole('alert')).toContainText('This DSH profile cannot be repaired.');
  const readsBefore = (await nativeCalls(page, 'list_sources')).length;
  await expect
    .poll(async () => (await nativeCalls(page, 'list_sources')).length, { timeout: 8000 })
    .toBeGreaterThanOrEqual(readsBefore + 2);
  await expect(row).toContainText('Plugin conflict');
  await expect(row.getByRole('alert')).toHaveCount(1);
  await expect(row.getByRole('alert')).toContainText('This DSH profile cannot be repaired.');
});

// BP-109: the pairing window stays mounted while Advanced re-enrolls the
// server in a separate native window. The enrollment's hub-state-changed event
// must refresh the window's service projection and recover from the stale
// settings start failure instead of keeping the old CTA-only error.
test('BP-109 pairing recovers after re-enrollment emits a state change while the window stays mounted', async (t) => {
  const page = await nativeWindowTest(t, {
    route: '/pairing',
    config: {
      settings: {
        ...NATIVE_SERVICE_FIELDS,
        mode: 'standalone',
        accountEmail: null,
        standalone: NATIVE_BOUND_SERVER,
        error: 'The self-hosted server configuration could not be read.'
      },
      signIn: { state: 'idle', url: null, error: null },
      owner: {
        runtime: nativeRuntime([], 'disabled'),
        clients: [],
        paired_devices: [],
        pairing_requests: []
      },
      controls: [],
      readError: 'WhaleRein Hub could not reach its local service.',
      beginError:
        'The self-hosted server configuration could not be read. Re-enroll the server in Advanced, then try again.',
      failBegin: true
    }
  });
  await expect(page.getByText("Standalone pairing couldn't start", { exact: true })).toBeVisible();
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'error');
  await expect(button(page, 'Open Advanced settings')).toBeVisible();
  await expect(button(page, 'Try again')).toHaveCount(0);
  await expect(page.getByRole('img', { name: 'Pairing QR code' })).toHaveCount(0);
  assert.equal((await nativeCalls(page, 'begin_standalone_pairing')).length, 1);
  const serviceCallsBefore = (await nativeCalls(page, 'service_settings')).length;
  assert.ok(serviceCallsBefore >= 1);
  assert.equal((await nativeCalls(page, 'pairing_status')).length, 0);

  // Advanced re-enrolls the server successfully and emits hub-state-changed;
  // the pairing window is still mounted because native Advanced is a separate
  // window rather than a route swap.
  await page.evaluate(() => {
    window.__nativeIpc.settings.error = undefined;
    window.__nativeIpc.settings.standalone = {
      accessOrigin: 'https://access.example.test',
      displayName: 'Studio Mac',
      hostId: 'host-test-1',
      authorityId: 'auth-1',
      caConfigured: false
    };
    window.__nativeIpc.failBegin = false;
    window.__nativeIpc.fireState();
  });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting', {
    timeout: 4000
  });
  await expect(page.getByRole('img', { name: 'Pairing QR code' })).toBeVisible();
  await expect(page.getByText("Standalone pairing couldn't start", { exact: true })).toHaveCount(0);
  await expect(page.getByText('https://access.example.test', { exact: true })).toBeVisible();
  assert.equal((await nativeCalls(page, 'begin_standalone_pairing')).length, 2);
  assert.ok((await nativeCalls(page, 'service_settings')).length > serviceCallsBefore);
  assert.equal((await nativeCalls(page, 'pairing_status')).length, 1);
});

test('BP-109 legacy relay pairing window recovers after re-enrollment becomes healthy', async (t) => {
  const page = await nativeWindowTest(t, {
    route: '/pairing',
    config: {
      settings: {
        ...NATIVE_SERVICE_FIELDS,
        mode: 'standalone',
        accountEmail: null,
        standalone: null,
        legacyStandaloneRelay: true
      },
      signIn: { state: 'idle', url: null, error: null },
      owner: {
        runtime: nativeRuntime([], 'disabled'),
        clients: [],
        paired_devices: [],
        pairing_requests: []
      },
      controls: [],
      readError: 'WhaleRein Hub could not reach its local service.',
      beginError:
        'This Hub was configured with an old relay address. Re-enroll it with a new enrollment code, then try again.',
      failBegin: true
    }
  });
  await expect(page.getByText('Older relay configuration', { exact: true })).toBeVisible();
  await expect(button(page, 'Open Advanced settings')).toBeVisible();
  await expect(button(page, 'Try again')).toHaveCount(0);
  await page.evaluate(() => {
    window.__nativeIpc.settings.legacyStandaloneRelay = false;
    window.__nativeIpc.settings.standalone = {
      accessOrigin: 'https://access.example.test',
      displayName: 'Studio Mac',
      hostId: 'host-test-1',
      authorityId: 'auth-1',
      caConfigured: false
    };
    window.__nativeIpc.failBegin = false;
    window.__nativeIpc.fireState();
  });
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'waiting', {
    timeout: 4000
  });
  await expect(page.getByRole('img', { name: 'Pairing QR code' })).toBeVisible();
  await expect(page.getByText('Older relay configuration', { exact: true })).toHaveCount(0);
  await expect(page.getByText('https://access.example.test', { exact: true })).toBeVisible();
  assert.equal((await nativeCalls(page, 'begin_standalone_pairing')).length, 2);
});

// BP-110: an OwnerConnections action error raised during a read outage must
// clear after the service recovers and the global connectivity notice clears,
// even though the recovered owner snapshot is identical. A rejection while
// reads stay healthy is kept across polls until the device state changes.
test('BP-110 OwnerConnections error clears only after an observed read outage recovers', async (t) => {
  const client = {
    device_id: 'phone-1',
    display_name: 'Work phone',
    platform: 'iOS',
    connected_at: NATIVE_STARTED_AT + 1000,
    last_activity: NATIVE_STARTED_AT + 2000,
    agents: [{ agent_id: 'agent-1', name: 'DSH · web' }],
    sessions: 1,
    watches: 2
  };
  const page = await nativeWindowTest(t, {
    route: '/settings',
    config: {
      settings: {
        ...NATIVE_SERVICE_FIELDS,
        mode: 'standalone',
        accountEmail: null,
        standalone: NATIVE_BOUND_SERVER
      },
      signIn: { state: 'idle', url: null, error: null },
      owner: {
        runtime: nativeRuntime([nativeAttachedSource('dsh', 'DSH · web')], 'disabled'),
        clients: [client],
        paired_devices: [{ ...client, connected: true, revoked: false }],
        pairing_requests: []
      },
      controls: [nativeSourceControl({ clients: 1 })],
      readError: 'WhaleRein Hub could not reach its local service.',
      toggleError: NATIVE_LOCAL_SERVICE_ERROR,
      deviceError: NATIVE_LOCAL_SERVICE_ERROR
    }
  });
  const devices = page.getByRole('region', { name: 'Devices' });
  const disconnect = button(page, 'Disconnect Work phone');
  await expect(disconnect).toBeVisible();
  await expect(disconnect).toBeEnabled();

  // The action fails while the local service is down; the next poll also fails
  // and shows the global connectivity notice with Retry.
  await page.evaluate(() => {
    window.__nativeIpc.failReads = true;
  });
  await disconnect.click();
  await expect(devices.getByRole('alert')).toContainText('could not reach its local service');
  await expect(page.getByRole('button', { name: 'Retry', exact: true })).toBeVisible({
    timeout: 5000
  });
  // While the outage lasts, both the Devices error and the global notice stay.
  await expect(devices.getByRole('alert')).toHaveCount(1);
  await expect(page.getByRole('button', { name: 'Retry', exact: true })).toBeVisible();

  // Reads recover and return the same device snapshot; the global notice and
  // the stale Devices connectivity error clear together.
  const ownerCallsBefore = (await nativeCalls(page, 'owner_snapshot')).length;
  await page.evaluate(() => {
    window.__nativeIpc.failReads = false;
  });
  await expect
    .poll(async () => (await nativeCalls(page, 'owner_snapshot')).length, { timeout: 8000 })
    .toBeGreaterThanOrEqual(ownerCallsBefore + 2);
  await expect(page.getByRole('button', { name: 'Retry', exact: true })).toHaveCount(0);
  await expect(devices.getByRole('alert')).toHaveCount(0, { timeout: 2000 });
  await expect(disconnect).toBeEnabled();

  // A later action rejection while reads stay healthy must not be cleared by
  // identical polls; it clears only when the device snapshot changes.
  await page.evaluate(() => {
    window.__nativeIpc.failDevice = true;
  });
  await disconnect.click();
  await expect(devices.getByRole('alert')).toContainText('could not reach its local service');
  const healthyReadsBefore = (await nativeCalls(page, 'owner_snapshot')).length;
  await expect
    .poll(async () => (await nativeCalls(page, 'owner_snapshot')).length, { timeout: 8000 })
    .toBeGreaterThanOrEqual(healthyReadsBefore + 2);
  await expect(devices.getByRole('alert')).toHaveCount(1);
  await page.evaluate(() => {
    window.__nativeIpc.failDevice = false;
  });
  await disconnect.click();
  await expect(devices.getByText('Work phone')).toHaveCount(1);
  await expect(devices.getByText('iOS · Offline')).toBeVisible();
  await expect(devices.getByRole('alert')).toHaveCount(0);
});

// BP-111: the visible CA input owns the value submitted. Switching from paste
// to file mode discards the hidden pasted PEM, so a rejected or cancelled file
// cannot send a CA; a slow File.text() read cannot overwrite newer paste text.
test('BP-111 enrollment file mode never submits a hidden pasted CA after a rejected file', async (t) => {
  const page = await windowTest(t, { scenario: 'signed-out' });
  const dialog = await openEnrollDialog(page);
  await dialog.getByLabel('Host enrollment code').fill(enrollCode('https://access.example.test'));
  await expect(page.getByText(/Server recognized:/)).toBeVisible();
  await dialog.getByRole('button', { name: /Custom CA certificate/ }).click();
  await button(page, 'Paste PEM text').click();
  await dialog.getByLabel('CA certificate PEM').fill(CA_PEM);

  const chooserPromise = page.waitForEvent('filechooser', { timeout: 3000 });
  await button(page, 'Choose a file').click();
  const chooser = await chooserPromise;
  await chooser.setFiles({
    name: 'broken.pem',
    mimeType: 'application/x-pem-file',
    buffer: Buffer.from('not a certificate')
  });
  await expect(page.getByText('That file does not contain a PEM certificate.')).toBeVisible();
  await expect(page.getByLabel('CA certificate file')).toHaveCount(1);
  await expect(page.getByLabel('CA certificate PEM')).toHaveCount(0);
  await expect(page.getByText(/Selected /)).toHaveCount(0);
  await expect(page.getByRole('button', { name: 'Remove' })).toHaveCount(0);

  await page.evaluate(() => window.__whaleReinHubMock.resetCalls());
  await button(page, 'Connect and verify').click();
  await waitForCall(page, 'enroll_standalone_server', {
    displayName: 'Studio Mac',
    hasCa: false
  });
  assert.equal(
    await page.evaluate(() => window.__whaleReinHubMock.lastEnrollCaPem()),
    null,
    'a rejected file must not submit any hidden CA payload'
  );
  await expect(page.getByText('Self-hosted server connected', { exact: true })).toBeVisible();
});

test('BP-111 a slow CA file read cannot overwrite newer pasted CA input', async (t) => {
  const page = await windowTest(t, { scenario: 'signed-out' });
  await page.evaluate(() => {
    window.__pendingCaReads = [];
    const original = File.prototype.text;
    File.prototype.text = function deferred() {
      return new Promise((resolve, reject) => {
        window.__pendingCaReads.push({
          resolve: () => resolve(original.call(this)),
          reject
        });
      });
    };
  });
  const dialog = await openEnrollDialog(page);
  await dialog.getByLabel('Host enrollment code').fill(enrollCode('https://access.example.test'));
  await expect(page.getByText(/Server recognized:/)).toBeVisible();
  await dialog.getByRole('button', { name: /Custom CA certificate/ }).click();
  await page.evaluate(() => {
    window.__caFileInput = document.querySelector('input[type="file"]');
  });
  assert.equal(await page.evaluate(() => Boolean(window.__caFileInput)), true);
  await page.getByLabel('CA certificate file').setInputFiles({
    name: 'ca.pem',
    mimeType: 'application/x-pem-file',
    buffer: Buffer.from(CA_PEM)
  });
  // The file read is now suspended at the deferred File.text(); nothing has
  // resolved yet, so the race ordering is controlled by this test.
  await page.waitForFunction(() => window.__pendingCaReads.length === 1);
  // Switch to paste while the file read is still pending, then type a
  // different CA into the visible field before the old read resolves.
  await button(page, 'Paste PEM text').click();
  // No trailing whitespace: enrollment trims the CA before submitting, so this
  // exact visible text is also the exact payload the bridge must receive.
  const CUSTOM_PEM = '-----BEGIN CERTIFICATE-----\nCUSTOM-PASTED-CA\n-----END CERTIFICATE-----';
  await dialog.getByLabel('CA certificate PEM').fill(CUSTOM_PEM);
  await expect(dialog.getByLabel('CA certificate PEM')).toHaveValue(CUSTOM_PEM);
  // Resolve the superseded read explicitly. The file input is cleared in the
  // read's `finally`, so an empty file list is the settlement signal that the
  // stale continuation has fully run (and either applied or rejected its CA).
  await page.evaluate(() => window.__pendingCaReads.shift().resolve());
  await page.waitForFunction(
    () =>
      window.__caFileInput instanceof HTMLInputElement && window.__caFileInput.files.length === 0
  );
  await expect(dialog.getByLabel('CA certificate PEM')).toHaveValue(CUSTOM_PEM);
  await expect(page.getByText(/Selected /)).toHaveCount(0);
  await expect(page.getByLabel('CA certificate file')).toHaveCount(0);

  await page.evaluate(() => window.__whaleReinHubMock.resetCalls());
  await button(page, 'Connect and verify').click();
  await waitForCall(page, 'enroll_standalone_server', {
    displayName: 'Studio Mac',
    hasCa: true
  });
  const submittedCa = await page.evaluate(() => window.__whaleReinHubMock.lastEnrollCaPem());
  assert.equal(submittedCa, CUSTOM_PEM, 'the submitted CA must be the visible pasted PEM');
  assert.notEqual(submittedCa, CA_PEM.trim(), 'the superseded file CA must not be submitted');
  await expect(page.getByText('Self-hosted server connected', { exact: true })).toBeVisible();
});

// BP-112: a rename failure belongs to the binding it was attempted against.
// Successful mode switches, disconnect/re-enroll and a refresh that observes a
// different binding clear it; a real failure on the same binding stays visible.
test('BP-112 Advanced clears a stale rename failure across mode switch and disconnect/re-enroll', async (t) => {
  const page = await windowTest(t, { route: '/advanced', scenario: 'standalone' });
  const connection = page.getByRole('region', { name: 'Connection' });
  await expect(connection).toContainText('https://access.example.test');
  const name = page.getByLabel('Display name');
  const save = button(page, 'Save name');

  await page.evaluate(() => window.__whaleReinHubMock.setDisplayNameFailure(true));
  await name.fill('Broken name');
  await save.click();
  await expect(connection.getByRole('alert')).toContainText(
    'The display name could not be saved. Try again.'
  );
  // A same-binding refresh that succeeds keeps the real in-progress failure.
  // Hold the service read so the in-flight state is observed before the
  // refreshed Host name renders through the StatusBar.
  const statusBar = page.locator('footer.status-bar');
  await expect(statusBar).toContainText('Studio Mac');
  const readsBefore = (await calls(page, 'service_settings')).length;
  await page.evaluate(() => {
    window.__whaleReinHubMock.holdNextServiceSettings();
    window.__whaleReinHubMock.setServiceHostName('Studio Mac Refreshed');
    window.dispatchEvent(new Event('focus'));
  });
  await expect
    .poll(async () => (await calls(page, 'service_settings')).length)
    .toBe(readsBefore + 1);
  await expect(statusBar).not.toContainText('Studio Mac Refreshed');
  await expect(connection.getByRole('alert')).toContainText(
    'The display name could not be saved. Try again.'
  );
  await page.evaluate(() => window.__whaleReinHubMock.releaseServiceSettings());
  await expect(statusBar).toContainText('Studio Mac Refreshed');
  await expect(connection.getByRole('alert')).toContainText(
    'The display name could not be saved. Try again.'
  );
  // Restore the Host name before later steps: the enrollment dialog seeds its
  // display-name field from `settings.hostName`.
  await page.evaluate(() => window.__whaleReinHubMock.setServiceHostName('Studio Mac'));

  await page.evaluate(() => window.__whaleReinHubMock.setDisplayNameFailure(false));
  await button(page, 'Use Cloud').click();
  await expect(connection.getByText('WhaleRein Cloud', { exact: true })).toBeVisible();
  await button(page, 'Switch to Standalone').click();
  await expect(connection.getByText('https://access.example.test')).toBeVisible();
  await expect(connection.getByRole('alert')).toHaveCount(0);
  await expect(name).toHaveValue('Studio Mac');
  await expect(save).toBeDisabled();

  // A failure recorded against the bound server must not survive disconnecting
  // it and enrolling a fresh server.
  await page.evaluate(() => window.__whaleReinHubMock.setDisplayNameFailure(true));
  await name.fill('Broken again');
  await save.click();
  await expect(connection.getByRole('alert')).toContainText(
    'The display name could not be saved. Try again.'
  );
  await page.evaluate(() => window.__whaleReinHubMock.setDisplayNameFailure(false));
  await button(page, 'Disconnect server…').click();
  await expect(connection.getByText('No self-hosted server connected')).toBeVisible();
  await expect(connection.getByRole('alert')).toHaveCount(0);

  await button(page, 'Connect server…').click();
  const dialog = page.getByRole('dialog');
  await dialog.getByLabel('Host enrollment code').fill(enrollCode('https://access.example.test'));
  await expect(page.getByText(/Server recognized:/)).toBeVisible();
  await button(page, 'Connect and verify').click();
  await expect(page.getByText('Self-hosted server connected', { exact: true })).toBeVisible();
  await button(page, 'Done').click();
  await expect(page.getByRole('dialog')).toHaveCount(0);
  await expect(connection).toContainText('https://access.example.test');
  await expect(connection.getByRole('alert')).toHaveCount(0);
  await expect(name).toHaveValue('Studio Mac');
});

// BP-113: once Advanced has loaded its settings, a later refresh failure keeps
// the loaded content but must still offer a Retry that recovers and moves
// focus to the restored section heading instead of dropping it to <body>.
test('BP-113 Advanced offers a working Retry after a post-load refresh failure', async (t) => {
  const page = await windowTest(t, { route: '/advanced', scenario: 'standalone' });
  const connection = page.getByRole('region', { name: 'Connection' });
  await expect(connection).toContainText('https://access.example.test');
  await page.evaluate(() => window.__whaleReinHubMock.setNetwork('error'));
  await page.evaluate(() => window.dispatchEvent(new Event('focus')));
  await expect(page.getByRole('alert')).toContainText('could not reach its local service');
  const retry = button(page, 'Retry');
  await expect(retry).toBeVisible();
  await expect(retry).toBeEnabled();
  // The previously loaded settings stay visible behind the notice.
  await expect(connection).toContainText('https://access.example.test');

  // A retry that fails again keeps the notice and leaves focus on Retry. The
  // held service read makes both its in-flight state and failed settlement
  // explicit: the notice changes only when the held read is released.
  await page.evaluate(() => window.__whaleReinHubMock.holdNextServiceSettings(true));
  await retry.click();
  await expect(page.getByRole('alert')).toContainText('could not reach its local service');
  await expect(retry).toBeFocused();
  await page.evaluate(() => window.__whaleReinHubMock.releaseServiceSettings());
  await expect(page.getByRole('alert')).toContainText('The service settings could not be read.');
  await expect(retry).toBeFocused();
  await expect(retry).toBeVisible();

  await page.evaluate(() => window.__whaleReinHubMock.setNetwork('ok'));
  await retry.click();
  await expect(page.getByRole('alert')).toHaveCount(0);
  await expect(page.getByRole('heading', { name: 'Connection', exact: true })).toBeFocused();
  await expect(connection).toContainText('https://access.example.test');
});

// BP-114: when the success view's automatic close fails, the owner gets a
// persistent Close/Try again action, the close is retried automatically a
// bounded number of times, and a manual retry still works.
test('BP-114 a failed pairing auto-close offers Close and Try again and retries boundedly', async (t) => {
  const AUTO_CLOSE_MS = 1200;
  const page = await windowTest(t, {
    route: '/pairing',
    pairing: 'paired',
    pausedClock: true
  });
  await page.clock.runFor(1);
  await expect(page.getByRole('heading', { name: 'Paired with New phone' })).toBeVisible();
  const pairedStatus = page.locator('.pairing-success');
  assert.equal((await calls(page, 'close_window')).length, 0);
  // First automatic attempt: the fake clock fires the 1.2 s timer exactly, and
  // the held close keeps the attempt in flight until explicitly released.
  await page.evaluate(() => window.__whaleReinHubMock.holdNextWindowClose(true));
  await page.clock.runFor(AUTO_CLOSE_MS);
  await expect.poll(async () => (await calls(page, 'close_window')).length).toBe(1);
  await page.evaluate(() => window.__whaleReinHubMock.releaseWindowClose());
  await expect(page.getByText('The window could not close', { exact: true })).toBeVisible();
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'paired');
  await expect(button(page, 'Close')).toBeVisible();
  await expect(button(page, 'Try again')).toBeVisible();
  await expect(button(page, 'Pair another')).toBeVisible();
  await expect(pairedStatus).toContainText('Trying again');

  // Two automatic reschedules fail as well; the third failure exhausts the
  // bounded attempts instead of looping forever.
  await page.evaluate(() => window.__whaleReinHubMock.holdNextWindowClose(true));
  await page.clock.runFor(AUTO_CLOSE_MS);
  await expect.poll(async () => (await calls(page, 'close_window')).length).toBe(2);
  await page.evaluate(() => window.__whaleReinHubMock.releaseWindowClose());
  await expect(pairedStatus).toContainText('Trying again');
  await page.evaluate(() => window.__whaleReinHubMock.holdNextWindowClose(true));
  await page.clock.runFor(AUTO_CLOSE_MS);
  await expect.poll(async () => (await calls(page, 'close_window')).length).toBe(3);
  await page.evaluate(() => window.__whaleReinHubMock.releaseWindowClose());
  await expect(pairedStatus).toContainText('The window could not close. Close it or try again.');
  // Advancing far past every configured auto-close interval on the fake clock
  // proves no retry timer remains pending after the third attempt.
  await page.clock.runFor(60_000);
  assert.equal((await calls(page, 'close_window')).length, 3);
  await expect(page.locator('main')).toHaveAttribute('data-phase', 'paired');
  await expect(pairedStatus).toContainText('The window could not close. Close it or try again.');
  await expect(button(page, 'Close')).toBeVisible();
  await expect(button(page, 'Try again')).toBeVisible();

  // The explicit retry closes the window once the failure clears.
  await button(page, 'Try again').click();
  await expect(page.getByText('This window is closed')).toBeVisible();
  assert.equal((await calls(page, 'close_window')).length, 4);
});

test('BP-114 pairing auto-close recovers automatically after a transient close failure', async (t) => {
  const AUTO_CLOSE_MS = 1200;
  const page = await windowTest(t, {
    route: '/pairing',
    pairing: 'paired',
    pausedClock: true
  });
  await page.clock.runFor(1);
  await expect(page.getByRole('heading', { name: 'Paired with New phone' })).toBeVisible();
  const pairedStatus = page.locator('.pairing-success');
  await page.evaluate(() => window.__whaleReinHubMock.holdNextWindowClose(true));
  await page.clock.runFor(AUTO_CLOSE_MS);
  await expect.poll(async () => (await calls(page, 'close_window')).length).toBe(1);
  await page.evaluate(() => window.__whaleReinHubMock.releaseWindowClose());
  await expect(page.getByText('The window could not close', { exact: true })).toBeVisible();
  await expect(pairedStatus).toContainText('Trying again');
  // The single rescheduled attempt fires on the next fake-clock interval and
  // succeeds without any user interaction.
  await page.clock.runFor(AUTO_CLOSE_MS);
  await expect(page.getByText('This window is closed')).toBeVisible();
  assert.equal((await calls(page, 'close_window')).length, 2);
});

test('BUG-14 SettingsWindow disables row controls during confirm_native and surfaces confirm errors', async (t) => {
  const readyControl = nativeSourceControl({
    id: 'dsh_web',
    product: 'dsh',
    label: 'DSH · web',
    status: 'ready',
    remoteEnabled: true,
    canToggle: true,
    appServer: {
      state: 'ready',
      bundledVersion: '1.0.0',
      installedVersion: '1.0.0',
      runningVersion: '1.0.0',
      detail: null,
      repairable: false
    }
  });
  const missingControl = {
    ...readyControl,
    remoteEnabled: false,
    canToggle: false,
    appServer: {
      state: 'missing',
      bundledVersion: '1.0.0',
      installedVersion: null,
      runningVersion: null,
      detail: null,
      repairable: true
    }
  };
  const page = await nativeWindowTest(t, {
    config: {
      settings: {
        ...NATIVE_SERVICE_FIELDS,
        mode: 'cloud',
        accountEmail: 'owner@example.test',
        standalone: null,
        error: null,
        preventSleep: false
      },
      signIn: { state: 'signedIn', url: null, detail: null },
      owner: {
        runtime: nativeRuntime([nativeAttachedSource('dsh', 'DSH · web')]),
        clients: [],
        paired_devices: []
      },
      controls: [readyControl]
    }
  });

  // Patch the native IPC double to support holding confirm_native and handling
  // uninstall_app_server.
  await page.evaluate((afterUninstall) => {
    const state = window.__nativeIpc;
    const origInvoke = window.__TAURI_INTERNALS__.invoke;
    state.pendingConfirm = null;
    state.afterUninstall = afterUninstall;
    window.__TAURI_INTERNALS__.invoke = async (command, args) => {
      if (command === 'confirm_native') {
        state.calls.push({ command, args });
        return await new Promise((resolve, reject) => {
          state.pendingConfirm = { resolve, reject };
        });
      }
      if (command === 'uninstall_app_server') {
        state.calls.push({ command, args });
        state.controls = [state.afterUninstall];
        return { sources: JSON.parse(JSON.stringify(state.controls)), restartRequired: false };
      }
      return origInvoke(command, args);
    };
  }, missingControl);

  const row = page.locator('li.agent').filter({ hasText: 'DSH · web' });
  await expect(row).toBeVisible();
  await row.locator('button.agent-disclosure').click();
  const reinstallBtn = row.getByRole('button', { name: /Reinstall DSH plugin/i });
  const uninstallBtn = row.getByRole('button', { name: /Uninstall DSH plugin/i });
  const rowSwitch = row.getByRole('switch');
  await expect(reinstallBtn).toBeEnabled();
  await expect(uninstallBtn).toBeEnabled();
  await expect(rowSwitch).toBeEnabled();

  // Trigger uninstall: confirm_native is held open. Row controls must all be
  // disabled while the native confirmation dialog is pending.
  await uninstallBtn.click();
  await expect.poll(async () => (await nativeCalls(page, 'confirm_native')).length).toBe(1);
  await expect(reinstallBtn).toBeDisabled();
  await expect(uninstallBtn).toBeDisabled();
  await expect(rowSwitch).toBeDisabled();

  // If confirm_native rejects, the error must be surfaced inline on the row
  // (not lost as an unhandled rejection) and controls must re-enable.
  await page.evaluate(() => {
    window.__nativeIpc.pendingConfirm.reject(new Error('Native dialog failed'));
    window.__nativeIpc.pendingConfirm = null;
  });
  await expect(row.getByRole('alert')).toContainText('Native dialog failed');
  await expect(reinstallBtn).toBeEnabled();
  await expect(uninstallBtn).toBeEnabled();
  await expect(rowSwitch).toBeEnabled();
  assert.equal((await nativeCalls(page, 'uninstall_app_server')).length, 0);

  // Confirming proceeds with uninstall and updates controls cleanly.
  await uninstallBtn.click();
  await expect.poll(async () => (await nativeCalls(page, 'confirm_native')).length).toBe(2);
  await expect(reinstallBtn).toBeDisabled();
  await page.evaluate(() => {
    window.__nativeIpc.pendingConfirm.resolve(true);
    window.__nativeIpc.pendingConfirm = null;
  });
  await expect.poll(async () => (await nativeCalls(page, 'uninstall_app_server')).length).toBe(1);
  await expect(row.getByRole('button', { name: /Install DSH App Server/i })).toBeVisible();
});
