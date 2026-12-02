import assert from 'node:assert/strict';
import { after, before, test } from 'node:test';
import { capture, openPage, settleFonts, startHarness, writeEvidence } from './harness.mjs';

let harness;

before(async () => {
  harness = await startHarness();
});

after(async () => {
  await harness?.close();
});

function url(path, options = {}) {
  const params = new URLSearchParams();
  if (options.scenario) params.set('scenario', options.scenario);
  if (options.pairing) params.set('pairing', options.pairing);
  return `${harness.baseURL}/?${params.toString()}#${path}`;
}

async function open(path = '/settings', options = {}) {
  const contextOptions = {};
  if (options.viewport) contextOptions.viewport = options.viewport;
  if (options.colorScheme) contextOptions.colorScheme = options.colorScheme;
  const { context, page } = await openPage(harness.browser, contextOptions);
  if (options.theme) {
    await page.addInitScript((theme) => {
      try {
        localStorage.setItem('whalerein-hub.theme', theme);
      } catch {
        // Storage is optional in this test context.
      }
    }, options.theme);
  }
  await page.goto(url(path, options));
  await settleFonts(page);
  return { context, page };
}

async function phase(page, expected) {
  await page.waitForFunction(
    (value) => document.querySelector('main')?.getAttribute('data-phase') === value,
    expected,
    { timeout: 8000 }
  );
}

async function callFor(page, command, timeout = 5000) {
  await page.waitForFunction(
    (name) => window.__whaleReinHubMock?.calls.some((call) => call.command === name),
    command,
    { timeout }
  );
  return page.evaluate(
    (name) => window.__whaleReinHubMock.calls.filter((call) => call.command === name).at(-1),
    command
  );
}

async function callCount(page, command) {
  return page.evaluate(
    (name) => window.__whaleReinHubMock.calls.filter((call) => call.command === name).length,
    command
  );
}

async function bodyText(page) {
  return page.locator('body').innerText();
}

function contains(text, expected, message = '') {
  assert.ok(text.includes(expected), `${message} Expected to find ${JSON.stringify(expected)}`);
}

function excludes(text, expected, message = '') {
  assert.ok(!text.includes(expected), `${message} Did not expect ${JSON.stringify(expected)}`);
}

test('settings renders safe projections and every source action invokes the bridge', async () => {
  const { context, page } = await open('/settings');
  try {
    await phase(page, 'ready');
    await page.getByRole('heading', { name: 'WhaleRein Hub', level: 1 }).waitFor();
    const text = await bodyText(page);

    contains(text, 'WhaleRein Hub');
    contains(text, 'Standalone');
    contains(text, 'Host ID');
    contains(text, 'Studio Mac');
    contains(text, 'Local · this device');
    contains(text, 'Codex · Studio Mac');
    contains(text, 'DSH Web · Default profile');
    contains(text, 'DSH · web · :3080');
    contains(text, 'Codex · CLI only');
    contains(text, 'Needs DSH plugin');
    contains(text, 'Not installed');
    contains(text, 'Live');
    contains(text, 'Offline');
    contains(text, 'Approvals');
    excludes(text, 'Codex · MacBook Air');
    excludes(text, 'DSH · Legacy profile');
    excludes(text, 'Preview agent · unsupported build');
    excludes(text, 'Unsupported');
    excludes(text, 'No supported agents discovered');

    const installPlugin = page.getByRole('button', {
      name: 'Install plugin for DSH · web · :3080'
    });
    assert.equal(await installPlugin.count(), 1, 'a running plugin-less DSH profile offers install');
    await installPlugin.click();
    const install = await callFor(page, 'install_dsh_plugin');
    assert.deepEqual(install.args, { profile: 'web' });
    await page
      .locator('li.source')
      .filter({ hasText: 'DSH · web · :3080' })
      .getByText('Plugin installed. Restart this DSH profile', { exact: false })
      .waitFor();
    assert.equal(
      await page.getByRole('button', { name: 'Attach DSH · web · :3080' }).isDisabled(),
      true,
      'a restart is still required before attach'
    );

    await page.getByRole('switch', { name: 'Show inactive sources' }).click();
    await page.getByText('DSH · Legacy profile').waitFor();
    const expanded = await bodyText(page);
    contains(expanded, 'Codex · MacBook Air');
    contains(expanded, 'Preview agent · unsupported build');
    contains(expanded, 'Unsupported');

    const offlineAttach = page.getByRole('button', {
      name: 'Attach Codex · MacBook Air'
    });
    assert.equal(await offlineAttach.isDisabled(), true);
    const unsupportedAttach = page.getByRole('button', {
      name: 'Attach Preview agent · unsupported build'
    });
    assert.equal(await unsupportedAttach.isDisabled(), true);

    const share = page.getByRole('switch', { name: 'Share Codex · Studio Mac' });
    assert.equal(await share.getAttribute('aria-checked'), 'true');
    await share.click();
    const setChecked = await callFor(page, 'set_checked');
    assert.deepEqual(setChecked.args, {
      registration: 'reg_codex_studio',
      checked: false
    });
    await page.waitForFunction(
      () =>
        document
          .querySelector('[role="switch"][aria-label="Share Codex · Studio Mac"]')
          ?.getAttribute('aria-checked') === 'false'
    );

    await page.getByRole('button', { name: 'Attach DSH Web · Default profile' }).click();
    const attach = await callFor(page, 'attach_source');
    assert.deepEqual(attach.args, { registration: 'reg_dsh_default' });
    await page
      .locator('li.source')
      .filter({ hasText: 'DSH Web · Default profile' })
      .getByText('Installed', { exact: true })
      .waitFor();
    const attached = page.locator('li.source').filter({ hasText: 'DSH Web · Default profile' });
    await attached.getByText('Attached', { exact: true }).first().waitFor();
    assert.equal(
      await attached.getByRole('button', { name: 'DSH Web · Default profile is attached' }).isDisabled(),
      true,
      'an attached source cannot be attached again'
    );

    await page.getByRole('button', { name: 'Add or refresh sources' }).click();
    const refresh = await callFor(page, 'refresh_sources');
    assert.equal(refresh.command, 'refresh_sources');

    await page.getByRole('button', { name: 'Standalone device pairing' }).click();
    await callFor(page, 'open_pairing_window');
    await phase(page, 'waiting');
  } finally {
    await context.close();
  }
});

test('settings covers loading, empty, offline and error states with remediation', async () => {
  {
    const { context, page } = await open('/settings', { scenario: 'loading' });
    try {
      await phase(page, 'loading');
      contains(await bodyText(page), 'Loading WhaleRein Hub');
      await phase(page, 'ready');
    } finally {
      await context.close();
    }
  }

  {
    const { context, page } = await open('/settings', { scenario: 'empty' });
    try {
      await phase(page, 'ready');
      const text = await bodyText(page);
      contains(text, 'No supported agents discovered');
      contains(text, 'Start DSH Web or Codex, then Add or refresh sources.');
      contains(text, 'never installs agent products');
      await page.getByRole('button', { name: 'Add or refresh sources' }).click();
      await callFor(page, 'refresh_sources');
    } finally {
      await context.close();
    }
  }

  {
    const { context, page } = await open('/settings', { scenario: 'offline' });
    try {
      await phase(page, 'ready');
      const text = await bodyText(page);
      contains(text, 'All discovered agents are offline');
      contains(text, 'Last known identities stay listed');
      contains(text, 'Needs DSH plugin');
      contains(text, 'Codex is not available or installed');
      excludes(text, 'Codex · MacBook Air');
      excludes(text, 'Preview agent · unsupported build');

      await page.getByRole('switch', { name: 'Show inactive sources' }).click();
      await page.getByText('Preview agent · unsupported build').waitFor();
      const expanded = await bodyText(page);
      contains(expanded, 'Codex · MacBook Air');
      contains(expanded, 'DSH · Legacy profile');
      contains(expanded, 'Unsupported');
      contains(expanded, 'Offline');
    } finally {
      await context.close();
    }
  }

  {
    const { context, page } = await open('/settings', { scenario: 'error' });
    try {
      await phase(page, 'error');
      const text = await bodyText(page);
      contains(text, "WhaleRein Hub couldn't load settings");
      contains(text, 'Quit and reopen WhaleRein Hub');
      excludes(text, '/Users/');
      excludes(text, 'abc123');
      excludes(text, 'token=');

      await page.getByRole('button', { name: 'Try again' }).click();
      await phase(page, 'error');
      await page.evaluate(() => window.__whaleReinHubMock.setNetwork('ok'));
      await page.getByRole('button', { name: 'Try again' }).click();
      await phase(page, 'ready');
      contains(await bodyText(page), 'DSH · web · :3080');
    } finally {
      await context.close();
    }
  }
});

test('service mode writes Cloud with an environment and requires a restart', async () => {
  const { context, page } = await open('/settings');
  try {
    await phase(page, 'ready');
    const standalone = page.getByRole('radio', { name: 'Standalone' });
    const cloud = page.getByRole('radio', { name: 'Cloud' });
    assert.equal(await standalone.getAttribute('aria-checked'), 'true');
    assert.equal(await cloud.getAttribute('aria-checked'), 'false');
    assert.equal(await page.getByRole('combobox', { name: 'Cloud environment' }).count(), 0);

    await cloud.click();
    const environment = page.getByRole('combobox', { name: 'Cloud environment' });
    await environment.waitFor();
    await environment.click();
    await page.getByRole('option', { name: 'Production' }).click();

    await page.getByRole('button', { name: 'Apply', exact: true }).click();
    const applied = await callFor(page, 'set_service_mode');
    assert.deepEqual(applied.args, { mode: 'cloud', cloudEnvironment: 'production' });

    await page.getByText('Restart WhaleRein Hub to apply', { exact: true }).waitFor();
    const pending = await bodyText(page);
    contains(pending, 'Production');
    contains(pending, 'Restart WhaleRein Hub');
    contains(pending, 'Standalone');

    await page.getByRole('button', { name: 'Restart WhaleRein Hub' }).click();
    const restarted = await callFor(page, 'restart_hub_app');
    assert.equal(restarted.command, 'restart_hub_app');

    const connect = page.getByRole('button', { name: 'Connect Cloud' });
    await connect.waitFor();
    await page
      .getByText('Restart WhaleRein Hub to apply', { exact: true })
      .waitFor({ state: 'hidden' });
    const appliedText = await bodyText(page);
    contains(appliedText, 'Active mode');
    contains(appliedText, 'Not enrolled');
    assert.equal(
      await page.getByRole('radio', { name: 'Cloud' }).getAttribute('aria-checked'),
      'true'
    );
  } finally {
    await context.close();
  }
});

test('saved Cloud choice survives reopening before restart', async () => {
  const { context, page } = await open('/settings');
  try {
    await phase(page, 'ready');
    await page.getByRole('radio', { name: 'Cloud' }).click();
    const environment = page.getByRole('combobox', { name: 'Cloud environment' });
    await environment.click();
    await page.getByRole('option', { name: 'Staging' }).click();
    await page.getByRole('button', { name: 'Apply', exact: true }).click();

    const applied = await callFor(page, 'set_service_mode');
    assert.deepEqual(applied.args, { mode: 'cloud', cloudEnvironment: 'staging' });
    await page.getByText('Restart WhaleRein Hub to apply', { exact: true }).waitFor();

    const before = await bodyText(page);
    contains(before, 'Active mode');
    contains(before, 'Standalone');
    contains(before, 'Staging');

    await page.reload();
    await settleFonts(page);
    await phase(page, 'ready');
    await page.getByText('Restart WhaleRein Hub to apply', { exact: true }).waitFor();

    assert.equal(
      await page.getByRole('radio', { name: 'Cloud' }).getAttribute('aria-checked'),
      'true'
    );
    assert.equal(
      await page.getByRole('combobox', { name: 'Cloud environment' }).innerText(),
      'Staging'
    );
    const after = await bodyText(page);
    contains(after, 'Active mode');
    contains(after, 'Standalone');
    contains(after, 'Configured');
    contains(after, 'Cloud');
  } finally {
    await context.close();
  }
});

test('cloud enrollment polls to approval and never claims enrollment early', async () => {
  const { context, page } = await open('/settings', { scenario: 'cloud-unenrolled' });
  try {
    await phase(page, 'ready');
    const initial = await bodyText(page);
    contains(initial, 'Cloud');
    contains(initial, 'Staging');
    contains(initial, 'Not enrolled');

    await page.getByRole('button', { name: 'Connect Cloud' }).click();
    const started = await callFor(page, 'begin_cloud_enrollment');
    assert.deepEqual(started.args, { cloudEnvironment: 'staging' });

    await page.getByText('Waiting for Cloud approval…').waitFor();
    const waiting = await bodyText(page);
    contains(waiting, 'Not enrolled');
    excludes(waiting, 'Cloud enrollment is approved.');
    excludes(waiting, 'console.test');

    await page.getByRole('button', { name: 'Open approval page' }).click();
    const opened = await callFor(page, 'open_external_url');
    const approvalUrl = opened.args?.url ?? '';
    assert.match(approvalUrl, /^https:\/\/console\.test\/enroll\?/);
    assert.match(approvalUrl, /environment=staging/);

    await callFor(page, 'cloud_enrollment_status');
    await page.evaluate(() => window.__whaleReinHubMock.setEnrollmentState('approved'));
    await page.getByText('Cloud enrollment is approved.').waitFor({ timeout: 8000 });

    const approved = await bodyText(page);
    contains(approved, 'Enrolled');
    assert.equal(await page.getByRole('button', { name: 'Connect Cloud' }).count(), 0);

    const calls = await callCount(page, 'cloud_enrollment_status');
    await page.waitForTimeout(1200);
    assert.equal(
      await callCount(page, 'cloud_enrollment_status'),
      calls,
      'enrollment polling stops after approval'
    );
  } finally {
    await context.close();
  }
});

test('cloud enrollment surfaces errors and stops polling', async () => {
  const { context, page } = await open('/settings', { scenario: 'cloud-unenrolled' });
  try {
    await phase(page, 'ready');
    await page.getByRole('button', { name: 'Connect Cloud' }).click();
    await page.getByText('Waiting for Cloud approval…').waitFor();
    await page.evaluate(() =>
      window.__whaleReinHubMock.setEnrollmentState('error', 'Approval was denied at the console.')
    );
    await page.getByText('Approval was denied at the console.').waitFor({ timeout: 8000 });
    const text = await bodyText(page);
    contains(text, 'Not enrolled');
    excludes(text, 'Cloud enrollment is approved.');
    const calls = await callCount(page, 'cloud_enrollment_status');
    await page.waitForTimeout(2000);
    assert.equal(
      await callCount(page, 'cloud_enrollment_status'),
      calls,
      'enrollment polling stops after an error'
    );
  } finally {
    await context.close();
  }

  {
    const { context, page } = await open('/settings', { scenario: 'enrollment-error' });
    try {
      await phase(page, 'ready');
      await page.getByRole('button', { name: 'Connect Cloud' }).click();
      await page
        .getByText('Cloud enrollment is not available for this Hub build.')
        .waitFor({ timeout: 8000 });
      assert.equal(await page.getByRole('button', { name: 'Open approval page' }).count(), 0);
      contains(await bodyText(page), 'Not enrolled');
    } finally {
      await context.close();
    }
  }
});

test('sources default to live and plugin-needed rows until Show inactive', async () => {
  const { context, page } = await open('/settings');
  try {
    await phase(page, 'ready');
    const toggle = page.getByRole('switch', { name: 'Show inactive sources' });
    assert.equal(await toggle.getAttribute('aria-checked'), 'false');

    const collapsed = await bodyText(page);
    contains(collapsed, 'Codex · Studio Mac');
    contains(collapsed, 'DSH Web · Default profile');
    contains(collapsed, 'DSH · web · :3080');
    contains(collapsed, 'Codex · CLI only');
    contains(collapsed, 'Needs DSH plugin');
    contains(collapsed, 'Codex is not available or installed');
    excludes(collapsed, 'Codex · MacBook Air');
    excludes(collapsed, 'DSH · Legacy profile');
    excludes(collapsed, 'Preview agent · unsupported build');

    await toggle.click();
    await page.getByText('DSH · Legacy profile').waitFor();
    assert.equal(await toggle.getAttribute('aria-checked'), 'true');
    const expanded = await bodyText(page);
    contains(expanded, 'Codex · MacBook Air');
    contains(expanded, 'Preview agent · unsupported build');
    contains(expanded, 'Unsupported');
    contains(expanded, '7 sources');

    await toggle.click();
    await page.getByText('DSH · Legacy profile').waitFor({ state: 'hidden' });
    assert.equal(await toggle.getAttribute('aria-checked'), 'false');
    excludes(await bodyText(page), 'Preview agent · unsupported build');
  } finally {
    await context.close();
  }
});

test('pairing window follows waiting, approved, expired and error states', async () => {
  {
    const { context, page } = await open('/pairing');
    try {
      await phase(page, 'waiting');
      const text = await bodyText(page);
      contains(text, 'Pair a device');
      contains(text.toUpperCase(), 'WHALEREIN HUB · STANDALONE');
      contains(text, 'Fingerprint');
      contains(text, '4F2A 9C1D 77B0 3E58');
      contains(text, 'WRH-4K7P-9Q2M');
      contains(text, 'Pending');
      contains(text, 'Waiting for a device');
      await page.getByRole('img', { name: 'Pairing QR code' }).waitFor();
      assert.ok((await page.locator('.qr span').count()) > 100, 'a real QR matrix is rendered');

      await page.evaluate(() =>
        window.__whaleReinHubMock.setPairingState('paired', 'Device approved.')
      );
      await phase(page, 'paired');
      contains(await bodyText(page), 'Device approved');
      const before = await callCount(page, 'pairing_status');
      await page.waitForTimeout(1500);
      assert.equal(
        await callCount(page, 'pairing_status'),
        before,
        'pairing status polling stops after approval'
      );
    } finally {
      await context.close();
    }
  }

  {
    const { context, page } = await open('/pairing', { pairing: 'link' });
    try {
      await phase(page, 'waiting');
      const text = await bodyText(page);
      contains(text, 'whalerein://pair?invitation=');
      contains(text, 'secret=deadbeef');
      await page.getByRole('img', { name: 'Pairing QR code' }).waitFor();
      assert.ok(
        (await page.locator('.qr span').count()) > 100,
        'the full invitation is encoded in the QR matrix'
      );
    } finally {
      await context.close();
    }
  }

  {
    const { context, page } = await open('/pairing');
    try {
      await phase(page, 'waiting');
      await page.getByRole('button', { name: 'Enter invitation instead' }).click();
      await page.getByLabel('Device invitation').fill('WRH-TEST-1234');
      await page.getByRole('button', { name: 'Submit invitation' }).click();
      const submitted = await callFor(page, 'submit_device_invitation');
      assert.deepEqual(submitted.args, { invitation: 'WRH-TEST-1234' });
      await phase(page, 'paired');
    } finally {
      await context.close();
    }
  }

  {
    const { context, page } = await open('/pairing', { pairing: 'expired' });
    try {
      await phase(page, 'expired');
      contains(await bodyText(page), 'Invitation expired');
      await page.getByRole('button', { name: 'Create a new invitation' }).click();
      await phase(page, 'waiting');
      contains(await bodyText(page), 'Pending');
    } finally {
      await context.close();
    }
  }

  {
    const { context, page } = await open('/pairing', { pairing: 'error' });
    try {
      await phase(page, 'error');
      const text = await bodyText(page);
      contains(text, 'Pairing stopped');
      contains(text, '[redacted path]');
      excludes(text, '/Users/');
      excludes(text, 'abc123');
      await page.getByRole('button', { name: 'Try again' }).click();
      await phase(page, 'waiting');
    } finally {
      await context.close();
    }
  }

  {
    const { context, page } = await open('/pairing');
    try {
      await phase(page, 'waiting');
      await page.getByRole('button', { name: 'Cancel pairing' }).click();
      const dialog = page.getByRole('alertdialog');
      await dialog.waitFor();
      await dialog.getByRole('button', { name: 'Cancel pairing' }).click();
      const cancelled = await callFor(page, 'cancel_standalone_pairing');
      assert.equal(cancelled.command, 'cancel_standalone_pairing');
      await callFor(page, 'close_window');
      await page.getByText('This window is closed').waitFor();
    } finally {
      await context.close();
    }
  }
});

test('keyboard focus is visible, Escape closes, and dialogs do not trap the window', async () => {
  {
    const { context, page } = await open('/settings');
    try {
      await phase(page, 'ready');
      assert.equal(await page.evaluate(() => document.activeElement?.id), 'window-title');
      await page.keyboard.press('Tab');
      const focus = await page.evaluate(() => {
        const element = document.activeElement;
        const style = getComputedStyle(element);
        return {
          tag: element?.tagName ?? '',
          outlineStyle: style.outlineStyle,
          outlineWidth: style.outlineWidth
        };
      });
      assert.equal(focus.tag, 'BUTTON');
      assert.notEqual(focus.outlineStyle, 'none');
      assert.ok(Number.parseFloat(focus.outlineWidth) >= 1);

      await page.keyboard.press('Escape');
      await callFor(page, 'close_window');
      await page.getByText('This window is closed').waitFor();
    } finally {
      await context.close();
    }
  }

  {
    const { context, page } = await open('/pairing');
    try {
      await phase(page, 'waiting');
      assert.equal(await page.evaluate(() => document.activeElement?.id), 'window-title');
      await page.getByRole('button', { name: 'Cancel pairing' }).click();
      const dialog = page.getByRole('alertdialog');
      await dialog.waitFor();
      assert.match(
        await page.evaluate(() => document.activeElement?.textContent ?? ''),
        /Keep pairing/
      );

      await page.keyboard.press('Escape');
      await dialog.waitFor({ state: 'hidden' });
      assert.equal(await callCount(page, 'close_window'), 0);

      await page.keyboard.press('Escape');
      await callFor(page, 'close_window');
      await page.getByText('This window is closed').waitFor();
    } finally {
      await context.close();
    }
  }
});

test('closing or leaving the pairing route releases its polling timer', async () => {
  const { context, page } = await open('/pairing');
  try {
    await phase(page, 'waiting');
    await page.waitForTimeout(1400);
    await page.evaluate(() => {
      window.location.hash = '#/settings';
    });
    await phase(page, 'ready');
    const before = await callCount(page, 'pairing_status');
    await page.waitForTimeout(1600);
    assert.equal(
      await callCount(page, 'pairing_status'),
      before,
      'no pairing_status poll runs after the pairing view is released'
    );
  } finally {
    await context.close();
  }
});

test('360 px windows do not overflow horizontally', async () => {
  for (const path of ['/settings', '/pairing']) {
    const { context, page } = await open(path, { viewport: { width: 360, height: 640 } });
    try {
      await phase(page, path === '/settings' ? 'ready' : 'waiting');
      const metrics = await page.evaluate(() => ({
        documentWidth: document.documentElement.scrollWidth,
        documentClient: document.documentElement.clientWidth,
        bodyWidth: document.body.scrollWidth,
        viewport: window.innerWidth
      }));
      assert.ok(
        metrics.documentWidth <= metrics.documentClient + 1,
        `${path} document overflowed: ${JSON.stringify(metrics)}`
      );
      assert.ok(
        metrics.bodyWidth <= metrics.documentClient + 1,
        `${path} body overflowed: ${JSON.stringify(metrics)}`
      );
      if (path === '/settings') {
        await capture(page, 'settings-360.png');
      } else {
        await capture(page, 'pairing-360.png');
      }
    } finally {
      await context.close();
    }
  }
});

test('theme follows system, light and dark package tokens', async () => {
  {
    const { context, page } = await open('/settings');
    try {
      await phase(page, 'ready');
      const read = () =>
        page.evaluate(() => ({
          theme: document.documentElement.dataset.theme ?? 'system',
          canvas: getComputedStyle(document.documentElement).getPropertyValue('--wr-canvas').trim()
        }));
      assert.deepEqual(await read(), { theme: 'system', canvas: '#f5f5f5' });

      await page.getByRole('button', { name: /Appearance: System/ }).click();
      assert.deepEqual(await read(), { theme: 'light', canvas: '#f5f5f5' });

      await page.getByRole('button', { name: /Appearance: Light/ }).click();
      assert.deepEqual(await read(), { theme: 'dark', canvas: '#202020' });

      await page.getByRole('button', { name: /Appearance: Dark/ }).click();
      assert.deepEqual(await read(), { theme: 'system', canvas: '#f5f5f5' });
    } finally {
      await context.close();
    }
  }

  {
    const { context, page } = await open('/settings', { colorScheme: 'dark' });
    try {
      await phase(page, 'ready');
      const read = await page.evaluate(() => ({
        theme: document.documentElement.dataset.theme ?? 'system',
        canvas: getComputedStyle(document.documentElement).getPropertyValue('--wr-canvas').trim()
      }));
      assert.deepEqual(read, { theme: 'system', canvas: '#202020' });
    } finally {
      await context.close();
    }
  }
});

test('no secret-looking strings or endpoints reach the DOM', async () => {
  const forbiddenText = [
    /\/Users\//,
    /abc123/,
    /\bBearer\s/i,
    /\bsk-[A-Za-z0-9]{4,}/,
    /-----BEGIN/,
    /https?:\/\//,
    /localhost/i,
    /\.sock\b/,
    /token=/i
  ];
  const forbiddenMarkup = [
    /\/Users\//,
    /abc123/,
    /\bBearer\s/i,
    /\bsk-[A-Za-z0-9]{4,}/,
    /-----BEGIN/,
    /(?:https?:\/\/)(?!www\.w3\.org)/i,
    /localhost/i,
    /\.sock\b/,
    /token=/i
  ];

  for (const target of [
    { path: '/settings' },
    { path: '/pairing' },
    { path: '/settings', scenario: 'cloud-unenrolled' },
    { path: '/settings', scenario: 'error' },
    { path: '/pairing', pairing: 'error' }
  ]) {
    const { context, page } = await open(target.path, target);
    try {
      await phase(
        page,
        target.path === '/settings'
          ? target.scenario === 'error'
            ? 'error'
            : 'ready'
          : target.pairing === 'error'
            ? 'error'
            : 'waiting'
      );
      const text = await bodyText(page);
      const html = await page.evaluate(() => document.body.innerHTML);
      for (const pattern of forbiddenText) {
        assert.ok(!pattern.test(text), `${target.path} text rendered ${pattern}`);
      }
      for (const pattern of forbiddenMarkup) {
        assert.ok(!pattern.test(html), `${target.path} markup rendered ${pattern}`);
      }
    } finally {
      await context.close();
    }
  }
});

test('capture AC-04 screenshots for both windows', async () => {
  const shots = [];

  {
    const { context, page } = await open('/settings', {
      theme: 'light',
      viewport: { width: 440, height: 820 }
    });
    try {
      await phase(page, 'ready');
      await page.evaluate(() => document.activeElement?.blur());
      shots.push({
        file: await capture(page, 'settings-light.png'),
        route: '#/settings',
        theme: 'light'
      });
    } finally {
      await context.close();
    }
  }

  {
    const { context, page } = await open('/settings', {
      theme: 'dark',
      viewport: { width: 440, height: 820 }
    });
    try {
      await phase(page, 'ready');
      await page.evaluate(() => document.activeElement?.blur());
      shots.push({
        file: await capture(page, 'settings-dark.png'),
        route: '#/settings',
        theme: 'dark'
      });
    } finally {
      await context.close();
    }
  }

  {
    const { context, page } = await open('/settings', {
      scenario: 'cloud',
      theme: 'light',
      viewport: { width: 440, height: 820 }
    });
    try {
      await phase(page, 'ready');
      contains(await bodyText(page), 'Northwind Studio · Design');
      contains(await bodyText(page), 'Enrolled');
      await page.evaluate(() => document.activeElement?.blur());
      shots.push({
        file: await capture(page, 'settings-cloud.png'),
        route: '#/settings',
        scenario: 'cloud',
        theme: 'light'
      });
    } finally {
      await context.close();
    }
  }

  {
    const { context, page } = await open('/pairing', {
      theme: 'light',
      viewport: { width: 440, height: 780 }
    });
    try {
      await phase(page, 'waiting');
      await page.evaluate(() => document.activeElement?.blur());
      shots.push({
        file: await capture(page, 'pairing-waiting.png'),
        route: '#/pairing',
        state: 'waiting'
      });
    } finally {
      await context.close();
    }
  }

  {
    const { context, page } = await open('/pairing', {
      pairing: 'paired',
      theme: 'light',
      viewport: { width: 440, height: 780 }
    });
    try {
      await phase(page, 'paired');
      await page.evaluate(() => document.activeElement?.blur());
      shots.push({
        file: await capture(page, 'pairing-approved.png'),
        route: '#/pairing',
        state: 'paired'
      });
    } finally {
      await context.close();
    }
  }

  {
    const { context, page } = await open('/settings', {
      scenario: 'empty',
      theme: 'light',
      viewport: { width: 440, height: 720 }
    });
    try {
      await phase(page, 'ready');
      await page.evaluate(() => document.activeElement?.blur());
      shots.push({
        file: await capture(page, 'settings-empty.png'),
        route: '#/settings',
        state: 'empty'
      });
    } finally {
      await context.close();
    }
  }

  await writeEvidence('screenshots.json', `${JSON.stringify(shots, null, 2)}\n`);
});
