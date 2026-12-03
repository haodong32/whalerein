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
  if (options.owner) params.set('owner', options.owner);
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

async function remoteState(page, expected) {
  await page.waitForFunction(
    (value) => document.querySelector('.remote-state')?.textContent?.trim() === value,
    expected,
    { timeout: 8000 }
  );
}

async function waitForCall(page, command, expectedArgs) {
  await page.waitForFunction(
    ([name, expected]) => {
      const calls = window.__whaleReinHubMock?.calls.filter((call) => call.command === name) ?? [];
      const last = calls.at(-1);
      return (
        Boolean(last) &&
        Object.entries(expected).every(([key, value]) => last.args?.[key] === value)
      );
    },
    [command, expectedArgs],
    { timeout: 8000 }
  );
  return page.evaluate(
    (name) => window.__whaleReinHubMock.calls.filter((call) => call.command === name).at(-1),
    command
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

function agentRow(page, label) {
  return page.locator('li.agent').filter({ hasText: label });
}

function agentSwitch(page, label) {
  return page.getByRole('switch', { name: `Remote control for ${label}` });
}

/** Wait until the switch round-trip finished and the row left its busy state. */
async function toggleIdle(page, label) {
  await page.waitForFunction(
    (text) => {
      const row = [...document.querySelectorAll('li.agent')].find((node) =>
        node.textContent?.includes(text)
      );
      return Boolean(row) && !row.hasAttribute('aria-busy');
    },
    label,
    { timeout: 8000 }
  );
}

test('remote access setup turns on through browser enrollment', async () => {
  const { context, page } = await open('/settings', { scenario: 'cloud-unenrolled' });
  try {
    await phase(page, 'ready');
    await remoteState(page, 'Setup needed');
    const initial = await bodyText(page);
    contains(initial, 'Turn on remote access');
    contains(initial, 'One browser approval connects this Mac to WhaleRein Cloud.');
    contains(initial, 'Finish remote access setup before devices can connect.');
    excludes(initial, 'Devices can use your WhaleRein Cloud account.');
    assert.equal(await page.getByRole('button', { name: 'Pair a device' }).count(), 0);
    assert.equal(await page.getByRole('button', { name: 'Choose another connection' }).count(), 1);
    excludes(initial, 'Service mode');

    await page.getByRole('button', { name: 'Turn on remote access' }).click();
    const started = await callFor(page, 'begin_cloud_enrollment');
    assert.deepEqual(started.args, { cloudEnvironment: 'staging' });
    await page.getByText('Waiting for browser approval').waitFor();
    const waiting = await bodyText(page);
    contains(waiting, 'Finish the approval in your browser.');
    excludes(waiting, 'Cloud setup is approved');
    excludes(waiting, 'console.test');

    await page.getByRole('button', { name: 'Open approval page' }).click();
    const opened = await callFor(page, 'open_external_url');
    const approvalUrl = opened.args?.url ?? '';
    assert.match(approvalUrl, /^https:\/\/console\.test\/enroll\?/);
    assert.match(approvalUrl, /environment=staging/);

    await callFor(page, 'cloud_enrollment_status');
    await page.evaluate(() => window.__whaleReinHubMock.setEnrollmentState('approved'));
    await remoteState(page, 'Restart needed');
    const approved = await bodyText(page);
    contains(approved, 'Cloud setup is approved. Restart WhaleRein Hub to finish.');
    excludes(approved, 'Connected through WhaleRein Cloud');
    assert.equal(await page.getByRole('button', { name: 'Change', exact: true }).count(), 0);
    assert.equal(await page.getByRole('button', { name: 'Turn on remote access' }).count(), 0);
    assert.equal(await page.getByRole('button', { name: 'Restart WhaleRein Hub' }).count(), 1);
    await page.getByText('Cloud setup approved — restart to finish').waitFor();

    await page.getByRole('button', { name: 'Restart WhaleRein Hub' }).click();
    await callFor(page, 'restart_hub_app');
    await remoteState(page, 'On');
    const connected = await bodyText(page);
    contains(connected, 'Connected through WhaleRein Cloud · Staging');

    assert.equal(await page.getByRole('button', { name: 'Change', exact: true }).count(), 1);
    await page.getByRole('button', { name: 'Change', exact: true }).click();
    await page.getByText('Host ID', { exact: true }).waitFor();
    assert.equal(
      await page.evaluate(() => document.activeElement?.id),
      'connection-settings',
      'Change opens and focuses the connection settings'
    );

    const polls = await callCount(page, 'cloud_enrollment_status');
    await page.waitForTimeout(1200);
    assert.equal(
      await callCount(page, 'cloud_enrollment_status'),
      polls,
      'enrollment polling stops after approval'
    );
  } finally {
    await context.close();
  }
});

test('agent remote control toggles on and off and reverts when the service fails', async () => {
  const { context, page } = await open('/settings');
  try {
    await phase(page, 'ready');
    const row = agentRow(page, 'Codex · Studio Mac');
    const toggle = agentSwitch(page, 'Codex · Studio Mac');
    assert.equal(await toggle.getAttribute('aria-checked'), 'true');
    await row.getByText('Ready', { exact: true }).waitFor();

    await toggle.click();
    const off = await waitForCall(page, 'set_source_remote_enabled', {
      id: 'codex_studio',
      enabled: false
    });
    assert.deepEqual(off.args, { id: 'codex_studio', enabled: false });
    await page.waitForFunction(
      () =>
        document
          .querySelector('[role="switch"][aria-label="Remote control for Codex · Studio Mac"]')
          ?.getAttribute('aria-checked') === 'false'
    );
    await row.getByText('Available', { exact: true }).waitFor();
    await toggleIdle(page, 'Codex · Studio Mac');

    await toggle.click();
    const on = await waitForCall(page, 'set_source_remote_enabled', {
      id: 'codex_studio',
      enabled: true
    });
    assert.deepEqual(on.args, { id: 'codex_studio', enabled: true });
    await row.getByText('Ready', { exact: true }).waitFor();
    await toggleIdle(page, 'Codex · Studio Mac');

    await page.evaluate(() => window.__whaleReinHubMock.setNetwork('error'));
    await toggle.click();
    await row.getByRole('alert').waitFor({ timeout: 8000 });
    assert.equal(
      await toggle.getAttribute('aria-checked'),
      'true',
      'a failed toggle reverts to the previous value'
    );
    const failure = await row.innerText();
    contains(failure, 'Try again.');
    excludes(failure, '/Users/');
    excludes(failure, 'token=');
    assert.equal(
      await page.evaluate(
        () =>
          window.__whaleReinHubMock.calls.filter((call) =>
            ['set_checked', 'attach_source', 'install_dsh_app_server'].includes(call.command)
          ).length
      ),
      0,
      'no retired backend commands are called'
    );
    await page.evaluate(() => window.__whaleReinHubMock.setNetwork('ok'));
  } finally {
    await context.close();
  }
});

test('a DSH agent that needs setup connects with the same switch', async () => {
  const { context, page } = await open('/settings');
  try {
    await phase(page, 'ready');
    const row = agentRow(page, 'DSH · web · :3080');
    const toggle = agentSwitch(page, 'DSH · web · :3080');
    await row.getByText('Not connected', { exact: true }).waitFor();
    assert.equal(await toggle.isDisabled(), false);

    await toggle.click();
    const call = await waitForCall(page, 'set_source_remote_enabled', {
      id: 'dsh_3080',
      enabled: true
    });
    assert.deepEqual(call.args, { id: 'dsh_3080', enabled: true });
    await row.getByText('Ready', { exact: true }).waitFor();
    assert.equal(await toggle.getAttribute('aria-checked'), 'true');
    assert.equal(await page.getByRole('button', { name: /attach|install/i }).count(), 0);
  } finally {
    await context.close();
  }
});

test('enabling_a_discovered_agent_preserves_keyboard_focus', async () => {
  const { context, page } = await open('/settings', { scenario: 'discovered' });
  try {
    await phase(page, 'ready');
    const registrationRow = page.locator('li.agent[data-agent-id="registration_codex_restored"]');
    await registrationRow.waitFor();
    const toggle = agentSwitch(page, 'Codex · Restored Mac');
    await toggle.focus();
    assert.equal(
      await page.evaluate(() => document.activeElement?.getAttribute('aria-label')),
      'Remote control for Codex · Restored Mac',
      'the switch starts focused'
    );

    await page.keyboard.press('Space');
    await waitForCall(page, 'set_source_remote_enabled', {
      id: 'registration_codex_restored',
      enabled: true
    });

    // The first enable replaces the registration key with the public id.
    const publicRow = page.locator('li.agent[data-agent-id="codex_restored"]');
    await publicRow.waitFor();
    assert.equal(
      await page.locator('li.agent[data-agent-id="registration_codex_restored"]').count(),
      0,
      'the registration-key row is gone'
    );
    await page.waitForFunction(
      () =>
        document.activeElement?.getAttribute('role') === 'switch' &&
        document.activeElement?.getAttribute('aria-label') ===
          'Remote control for Codex · Restored Mac',
      undefined,
      { timeout: 8000 }
    );
    assert.equal(
      await agentSwitch(page, 'Codex · Restored Mac').getAttribute('aria-checked'),
      'true'
    );
  } finally {
    await context.close();
  }
});

test('refresh_started_before_a_toggle_does_not_revert_the_toggle', async () => {
  const { context, page } = await open('/settings');
  try {
    await phase(page, 'ready');
    const row = agentRow(page, 'Codex · Studio Mac');
    const toggle = agentSwitch(page, 'Codex · Studio Mac');
    assert.equal(await toggle.getAttribute('aria-checked'), 'true');

    const before = await callCount(page, 'list_sources');
    // The refresh captures the pre-toggle controls, then stays in flight.
    await page.evaluate(() => window.__whaleReinHubMock.holdNextSourceResponses(2, 900));
    await page.getByRole('button', { name: 'Refresh agents' }).click();
    await page.waitForFunction(
      (count) =>
        (window.__whaleReinHubMock?.calls.filter((call) => call.command === 'list_sources')
          .length ?? 0) > count,
      before
    );

    // Toggle while that refresh is still waiting on its stale response.
    await toggle.click();
    await waitForCall(page, 'set_source_remote_enabled', {
      id: 'codex_studio',
      enabled: false
    });
    await row.getByText('Available', { exact: true }).waitFor({ timeout: 8000 });
    assert.equal(await toggle.getAttribute('aria-checked'), 'false');

    // The older refresh now resolves and must be discarded.
    await page.waitForTimeout(1200);
    assert.equal(
      await toggle.getAttribute('aria-checked'),
      'false',
      'an in-flight refresh does not revert the completed toggle'
    );
    await row.getByText('Available', { exact: true }).waitFor();
  } finally {
    await context.close();
  }
});

test('an agent that needs a restart keeps its switch disabled', async () => {
  const { context, page } = await open('/settings');
  try {
    await phase(page, 'ready');
    await page.getByRole('switch', { name: 'Show inactive agents' }).click();
    const row = agentRow(page, 'Codex · Workshop iMac');
    await row.getByText('Not available', { exact: true }).waitFor();
    const toggle = agentSwitch(page, 'Codex · Workshop iMac');
    assert.equal(await toggle.isDisabled(), true);
    contains(await row.innerText(), 'Restarting WhaleRein Hub is not enough.');
    excludes(await bodyText(page), 'Restart DSH');
  } finally {
    await context.close();
  }
});

test('approved Cloud setup asks for a restart before it claims On', async () => {
  const { context, page } = await open('/settings', { scenario: 'cloud-restart' });
  try {
    await phase(page, 'ready');
    await remoteState(page, 'Restart needed');
    const text = await bodyText(page);
    contains(text, 'Cloud setup is approved. Restart WhaleRein Hub to finish.');
    contains(text, 'Devices can connect after WhaleRein Hub restarts.');
    excludes(text, 'Connected through WhaleRein Cloud');
    excludes(text, 'Devices can use your WhaleRein Cloud account.');
    assert.equal(await page.getByRole('button', { name: 'Turn on remote access' }).count(), 0);
    assert.equal(await page.getByRole('button', { name: 'Restart WhaleRein Hub' }).count(), 1);

    await page.getByRole('button', { name: 'Restart WhaleRein Hub' }).click();
    await callFor(page, 'restart_hub_app');
    await remoteState(page, 'On');
    contains(await bodyText(page), 'Connected through WhaleRein Cloud · Staging');
  } finally {
    await context.close();
  }
});

test('a pending restart outranks a stopped link from the old process', async () => {
  const { context, page } = await open('/settings', { scenario: 'cloud-restart' });
  try {
    await phase(page, 'ready');
    await remoteState(page, 'Restart needed');

    await page.evaluate(() =>
      window.__whaleReinHubMock.setCloudState(
        'stopped',
        'The previous process stopped its Cloud link.'
      )
    );
    const before = await callCount(page, 'runtime_snapshot');
    await page.getByRole('button', { name: 'Refresh agents' }).click();
    await page.waitForFunction(
      (count) =>
        (window.__whaleReinHubMock?.calls.filter((call) => call.command === 'runtime_snapshot')
          .length ?? 0) > count,
      before
    );
    await page.waitForTimeout(300);
    assert.equal(
      await page.locator('.remote-state').innerText(),
      'Restart needed',
      'the stopped old link still waits for the pending restart'
    );
    const text = await bodyText(page);
    contains(text, 'Cloud setup is approved. Restart WhaleRein Hub to finish.');
    excludes(text, 'Cloud connection stopped');
    assert.equal(
      await page.locator('.remote-state').getAttribute('data-state'),
      'restart',
      'the saved choice waits for the restart instead of reporting a stopped link'
    );
  } finally {
    await context.close();
  }
});

test('setting up an agent that still needs a restart is reported honestly', async () => {
  const { context, page } = await open('/settings', { scenario: 'needsSetupRestart' });
  try {
    await phase(page, 'ready');
    const row = agentRow(page, 'DSH · web · :3080');
    const toggle = agentSwitch(page, 'DSH · web · :3080');
    await row.getByText('Not connected', { exact: true }).waitFor();

    await toggle.click();
    await waitForCall(page, 'set_source_remote_enabled', {
      id: 'dsh_3080',
      enabled: true
    });
    // The control now reports needsRestart, which is inactive until revealed.
    await page.getByRole('switch', { name: 'Show inactive agents' }).click();
    await row.getByText('Not available', { exact: true }).waitFor();
    assert.equal(await toggle.getAttribute('aria-checked'), 'false');
    assert.equal(await toggle.isDisabled(), true);
    contains(await row.innerText(), 'Restarting WhaleRein Hub is not enough.');
    await page.getByText('Set up. Restart DSH to finish.').waitFor();
  } finally {
    await context.close();
  }
});

test('unsaved connection changes are marked and confirmed before closing', async () => {
  const { context, page } = await open('/settings');
  try {
    await phase(page, 'ready');
    await page.locator('.advanced-summary').click();
    await page.getByRole('radio', { name: 'Cloud' }).click();
    contains(await page.locator('.advanced-summary').innerText(), 'Advanced · Unsaved changes');

    await page.getByRole('button', { name: 'Discard', exact: true }).click();
    await page.waitForFunction(
      () => !document.querySelector('.advanced-summary')?.textContent?.includes('Unsaved changes')
    );
    assert.equal(
      await page.getByRole('radio', { name: 'Standalone' }).getAttribute('aria-checked'),
      'true'
    );

    await page.getByRole('radio', { name: 'Cloud' }).click();
    await page.getByRole('button', { name: 'Close window' }).click();
    const dialog = page.getByRole('alertdialog');
    await dialog.waitFor();
    contains(await dialog.innerText(), 'Discard unsaved changes?');
    assert.equal(await callCount(page, 'close_window'), 0);

    await dialog.getByRole('button', { name: 'Keep editing' }).click();
    await dialog.waitFor({ state: 'hidden' });
    assert.equal(await callCount(page, 'close_window'), 0);
    contains(await page.locator('.advanced-summary').innerText(), 'Advanced · Unsaved changes');

    await page.getByRole('button', { name: 'Close window' }).click();
    await dialog.waitFor();
    await dialog.getByRole('button', { name: 'Discard changes' }).click();
    await callFor(page, 'close_window');
    await page.getByText('This window is closed').waitFor();
  } finally {
    await context.close();
  }
});

test('Codex setup confirms Desktop restart before executing or sharing', async () => {
  const { page, context } = await open('/settings', { scenario: 'codex-setup' });
  try {
    await phase(page, 'ready');
    await page.getByRole('button', { name: 'Connect Codex' }).click();
    const dialog = page.getByRole('dialog', { name: 'Restart Codex?' });
    await dialog.waitFor();
    assert.equal(await callCount(page, 'restart_codex_client'), 0);
    await dialog.getByRole('button', { name: 'Open CLI & connect' }).waitFor();
    await dialog.getByRole('button', { name: 'Restart Desktop & connect' }).click();
    const restart = await waitForCall(page, 'restart_codex_client', { client: 'desktop' });
    assert.equal(restart.args.client, 'desktop');
    await page.waitForFunction(
      () =>
        document
          .querySelector('[aria-label="Share sessions for Codex · Local"]')
          ?.getAttribute('aria-checked') === 'true'
    );
    assert.equal(await dialog.count(), 0);
  } finally {
    await context.close();
  }
});

test('Codex setup can explicitly launch CLI without selecting Desktop', async () => {
  const { page, context } = await open('/settings', { scenario: 'codex-setup' });
  try {
    await phase(page, 'ready');
    await page.getByRole('button', { name: 'Connect Codex' }).click();
    const dialog = page.getByRole('dialog', { name: 'Restart Codex?' });
    await dialog.getByRole('button', { name: 'Open CLI & connect' }).click();
    const restart = await waitForCall(page, 'restart_codex_client', { client: 'cli' });
    assert.equal(restart.args.id, 'codex-local');
    assert.equal(await callCount(page, 'restart_codex_client'), 1);
  } finally {
    await context.close();
  }
});

test('canceling Codex setup does not restart or share when the socket later appears', async () => {
  const { page, context } = await open('/settings', { scenario: 'codex-setup' });
  try {
    await phase(page, 'ready');
    await page.getByRole('button', { name: 'Connect Codex' }).click();
    const dialog = page.getByRole('dialog', { name: 'Restart Codex?' });
    await dialog.getByRole('button', { name: 'Cancel', exact: true }).click();
    await page.evaluate(() => window.__whaleReinHubMock.setCodexSocketReady());
    await page.getByText('Available', { exact: true }).waitFor();
    assert.equal(await callCount(page, 'restart_codex_client'), 0);
    assert.equal(
      await page.getByRole('switch', { name: 'Share sessions for Codex · Local' }).count(),
      0
    );
    await page.getByRole('button', { name: 'Connect Codex' }).click();
    await page.waitForFunction(
      () =>
        document
          .querySelector('[aria-label="Share sessions for Codex · Local"]')
          ?.getAttribute('aria-checked') === 'true'
    );
  } finally {
    await context.close();
  }
});

test('inactive agents stay behind the Show inactive agents toggle', async () => {
  const { context, page } = await open('/settings');
  try {
    await phase(page, 'ready');
    const toggle = page.getByRole('switch', { name: 'Show inactive agents' });
    assert.equal(await toggle.getAttribute('aria-checked'), 'false');
    contains(await bodyText(page), 'Show inactive agents (4)');

    const collapsed = await bodyText(page);
    contains(collapsed, '4 of 8 agents');
    contains(collapsed, 'One inactive agent still has remote control on.');
    contains(collapsed, 'Codex · Studio Mac');
    contains(collapsed, 'DSH · Default profile');
    contains(collapsed, 'DSH · web · :3080');
    contains(collapsed, 'Codex · Annex Mac');
    excludes(collapsed, 'Codex · Workshop iMac');
    excludes(collapsed, 'Codex · Office CLI');
    excludes(collapsed, 'DSH · Legacy profile');
    excludes(collapsed, 'Preview agent · unsupported build');

    await toggle.click();
    await page.getByText('Preview agent · unsupported build').waitFor();
    assert.equal(await toggle.getAttribute('aria-checked'), 'true');
    const expanded = await bodyText(page);
    contains(expanded, 'Codex · Workshop iMac');
    contains(expanded, 'Codex · Office CLI');
    contains(expanded, 'DSH · Legacy profile');
    contains(expanded, '8 agents');
    contains(expanded, 'Not running');
    contains(expanded, 'Not available');
    contains(expanded, 'Start this agent first.');
    contains(expanded, 'This agent type is not supported yet.');
    const legacy = agentRow(page, 'DSH · Legacy profile');
    contains(await legacy.innerText(), 'Remote control is on, but this agent is not running.');
    assert.equal(
      await agentSwitch(page, 'DSH · Legacy profile').getAttribute('aria-checked'),
      'true',
      'a checked offline agent stays discoverable behind Show inactive'
    );
    assert.equal(await agentSwitch(page, 'DSH · Legacy profile').isDisabled(), false);
    assert.equal(
      await agentSwitch(page, 'Preview agent · unsupported build').isDisabled(),
      true,
      'an unsupported agent cannot be switched on'
    );

    await toggle.click();
    await page.getByText('Codex · Office CLI').waitFor({ state: 'hidden' });
    excludes(await bodyText(page), 'DSH · Legacy profile');
    excludes(await bodyText(page), 'Preview agent · unsupported build');
  } finally {
    await context.close();
  }
});

test('an all-inactive list uses the total and reveals the hidden agents', async () => {
  const { context, page } = await open('/settings', { scenario: 'inactive' });
  try {
    await phase(page, 'ready');
    const text = await bodyText(page);
    contains(text, '0 of 2 agents');
    contains(text, 'No active agents');
    contains(text, 'Open DSH or Codex, then Refresh agents.');
    contains(text, 'All 2 agents are inactive. Show inactive agents to review them.');
    contains(text, 'Show inactive agents (2)');

    await page.getByRole('switch', { name: 'Show inactive agents' }).click();
    await page.getByText('DSH · Offline profile').waitFor();
    const expanded = await bodyText(page);
    contains(expanded, 'Codex · Office CLI');
    contains(expanded, '2 agents');
    contains(expanded, 'Start this agent first.');
    contains(expanded, 'Remote control is on, but this agent is not running.');
  } finally {
    await context.close();
  }
});

test('control status renders unregistered agents and outranks a stale attach', async () => {
  const cases = [
    {
      scenario: 'notRunning',
      status: 'Not running',
      detail: 'Start this agent first.',
      inactive: true
    },
    {
      scenario: 'needsSetup',
      status: 'Not connected',
      detail: 'Turn this on to set up the WhaleRein support.',
      inactive: false
    },
    {
      scenario: 'needsRestart',
      status: 'Not available',
      detail: 'Restarting WhaleRein Hub is not enough.',
      inactive: true
    },
    {
      scenario: 'unsupported',
      status: 'Not available',
      detail: 'This agent type is not supported yet.',
      inactive: true
    },
    {
      scenario: 'error',
      status: 'Error',
      detail: 'This agent reported an inconsistent state. Restart it and retry.',
      inactive: false
    }
  ];

  for (const expected of cases) {
    const { context, page } = await open('/settings', { scenario: expected.scenario });
    try {
      await phase(page, 'ready');
      if (expected.inactive) {
        contains(await bodyText(page), '1 of 2 agents');
        contains(await bodyText(page), 'Show inactive agents (1)');
        await page.getByRole('switch', { name: 'Show inactive agents' }).click();
      } else {
        contains(await bodyText(page), '2 agents');
      }
      const row = page
        .locator('li.agent')
        .filter({ has: page.locator('.agent-status', { hasText: expected.status }) })
        .first();
      await row.waitFor();
      const text = await row.innerText();
      contains(text, expected.status);
      contains(text, expected.detail);
      if (expected.scenario === 'error') {
        // The control detail wins over the snapshot's stale attach record.
        excludes(text, 'The runtime snapshot still reports an old connection.');
      }
    } finally {
      await context.close();
    }
  }
});

test('same-label controls and snapshot-only rows stay distinct', async () => {
  const { context, page } = await open('/settings', { scenario: 'merge' });
  try {
    await phase(page, 'ready');
    let text = await bodyText(page);
    contains(text, '2 of 4 agents');
    contains(text, 'Show inactive agents (2)');
    assert.equal(await page.locator('li.agent').count(), 2);
    contains(text, 'Available');
    excludes(text, 'Not running');

    await page.getByRole('switch', { name: 'Show inactive agents' }).click();
    await page.waitForFunction(() => document.querySelectorAll('li.agent').length === 4);
    text = await bodyText(page);
    contains(text, '4 agents');
    assert.equal(
      await page.locator('li.agent').filter({ hasText: 'Codex · Shared workstation' }).count(),
      2,
      'two controls with the same product and label stay distinct'
    );
    assert.equal(
      await page.locator('li.agent').filter({ hasText: 'DSH · Mirror profile' }).count(),
      2,
      'two snapshot-only rows with the same label do not collapse'
    );
    assert.deepEqual((await page.locator('.agent-status').allInnerTexts()).sort(), [
      'Available',
      'Available',
      'Not running',
      'Not running'
    ]);

    const shared = page.getByRole('switch', {
      name: 'Remote control for Codex · Shared workstation'
    });
    assert.equal(await shared.count(), 2);
    assert.equal(
      await shared.evaluateAll((nodes) => nodes.filter((node) => node.disabled).length),
      1,
      'the same-label controls keep their own switch state'
    );
    const mirror = page.getByRole('switch', { name: 'Remote control for DSH · Mirror profile' });
    assert.equal(await mirror.count(), 2);
    assert.equal(
      await mirror.evaluateAll((nodes) => nodes.filter((node) => node.disabled).length),
      2,
      'snapshot-only rows cannot be toggled'
    );

    await shared.nth(0).click();
    const call = await waitForCall(page, 'set_source_remote_enabled', {
      id: 'codex_shared_a',
      enabled: true
    });
    assert.deepEqual(call.args, { id: 'codex_shared_a', enabled: true });
  } finally {
    await context.close();
  }
});

test('Connecting Cloud does not claim devices can use the account', async () => {
  const { context, page } = await open('/settings', { scenario: 'connecting' });
  try {
    await phase(page, 'ready');
    await remoteState(page, 'Connecting');
    const text = await bodyText(page);
    contains(text, 'Connecting to WhaleRein Cloud…');
    contains(text, 'Devices can connect once this Mac finishes connecting to WhaleRein Cloud.');
    excludes(text, 'Devices can use your WhaleRein Cloud account.');
  } finally {
    await context.close();
  }
});

test('a successful runtime snapshot poll clears a stale row error', async () => {
  const { context, page } = await open('/settings');
  try {
    await phase(page, 'ready');
    const row = agentRow(page, 'Codex · Studio Mac');
    await page.evaluate(() => window.__whaleReinHubMock.setNetwork('error'));
    await agentSwitch(page, 'Codex · Studio Mac').click();
    await row.getByRole('alert').waitFor({ timeout: 8000 });
    contains(await row.innerText(), 'Try again.');

    await page.evaluate(() => window.__whaleReinHubMock.setNetwork('ok'));
    await row.getByRole('alert').waitFor({ state: 'hidden', timeout: 8000 });
    assert.equal(
      await agentSwitch(page, 'Codex · Studio Mac').getAttribute('aria-checked'),
      'true',
      'the failed switch is still reverted'
    );
  } finally {
    await context.close();
  }
});

test('older_overlapping_poll_does_not_overwrite_newer_poll', async () => {
  const { context, page } = await open('/settings', { scenario: 'degraded' });
  try {
    await phase(page, 'ready');
    await remoteState(page, 'Degraded');
    const before = await callCount(page, 'runtime_snapshot');

    // The first poll captures the degraded link and stays in flight long
    // enough for the next poll to resolve with the recovered one.
    await page.evaluate(() => window.__whaleReinHubMock.holdNextSourceResponses(2, 3400));
    await page.waitForFunction(
      (count) =>
        (window.__whaleReinHubMock?.calls.filter((call) => call.command === 'runtime_snapshot')
          .length ?? 0) > count,
      before,
      { timeout: 8000 }
    );
    await page.evaluate(() => window.__whaleReinHubMock.setCloudState('ready'));

    await remoteState(page, 'On');
    // Wait past the older response's resolution; it must not win.
    await page.waitForTimeout(1200);
    assert.equal(
      await page.locator('.remote-state').innerText(),
      'On',
      'the older poll response does not overwrite the newer recovered state'
    );
    excludes(await bodyText(page), 'Degraded');
  } finally {
    await context.close();
  }
});

test('Advanced applies the connection and restarts once', async () => {
  const { context, page } = await open('/settings');
  try {
    await phase(page, 'ready');
    const collapsed = await bodyText(page);
    excludes(collapsed, 'Host ID');
    excludes(collapsed, 'Schema');

    await page.getByText('Advanced', { exact: true }).click();
    await page.getByText('Host ID', { exact: true }).waitFor();
    const advanced = await bodyText(page);
    contains(advanced, 'Studio Mac');
    contains(advanced, 'Schema');
    contains(advanced, 'Uptime');
    contains(advanced, 'Build');
    contains(advanced, 'Currently using Standalone');

    await page.getByRole('radio', { name: 'Cloud' }).click();
    const environment = page.getByRole('combobox', { name: 'Cloud environment' });
    await environment.waitFor();
    await environment.click();
    await page.getByRole('option', { name: 'Production' }).click();
    contains(await page.locator('.advanced-summary').innerText(), 'Advanced · Unsaved changes');

    assert.equal(await page.getByRole('button', { name: 'Apply', exact: true }).count(), 0);
    const apply = page.getByRole('button', { name: 'Apply & Restart' });
    await apply.waitFor();
    await apply.click();

    const applied = await callFor(page, 'set_service_mode');
    assert.deepEqual(applied.args, { mode: 'cloud', cloudEnvironment: 'production' });
    await callFor(page, 'restart_hub_app');

    await remoteState(page, 'Setup needed');
    await page.getByRole('button', { name: 'Turn on remote access' }).waitFor();
    assert.equal(await environment.innerText(), 'Production');
    excludes(await bodyText(page), 'Apply & Restart');
    excludes(await page.locator('.advanced-summary').innerText(), 'Unsaved changes');
  } finally {
    await context.close();
  }
});

test('loading, empty, network and unavailable states explain the next action', async () => {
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
      contains(text, 'Open DSH or Codex, then Refresh agents.');
      const before = await callCount(page, 'list_sources');
      await page.getByRole('button', { name: 'Refresh agents' }).click();
      await page.waitForFunction(
        (count) =>
          (window.__whaleReinHubMock?.calls.filter((call) => call.command === 'list_sources')
            .length ?? 0) > count,
        before
      );
    } finally {
      await context.close();
    }
  }

  {
    const { context, page } = await open('/settings', { scenario: 'network-error' });
    try {
      await phase(page, 'error');
      const text = await bodyText(page);
      contains(text, "WhaleRein Hub couldn't load settings");
      contains(text, 'Quit and reopen WhaleRein Hub');
      excludes(text, '/Users/');
      excludes(text, 'abc123');
      excludes(text, 'token=');
      assert.equal(await page.getByRole('button', { name: 'Close window' }).count(), 1);
      assert.equal(await page.getByRole('button', { name: 'Quit WhaleRein Hub' }).count(), 1);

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

  {
    const { context, page } = await open('/settings', { scenario: 'unavailable' });
    try {
      await phase(page, 'ready');
      await remoteState(page, 'Error');
      contains(await bodyText(page), 'Restart WhaleRein Hub from the footer, then try again.');
      await page.getByRole('button', { name: 'Connection settings' }).click();
      await page.getByText('Host ID', { exact: true }).waitFor();
    } finally {
      await context.close();
    }
  }

  {
    const { context, page } = await open('/settings', { scenario: 'unconfigured' });
    try {
      await phase(page, 'ready');
      await remoteState(page, 'Off');
      const text = await bodyText(page);
      contains(text, 'Choose how devices reach this Mac.');
      await page.getByRole('button', { name: 'Choose connection' }).click();
      await page.getByText('Host ID', { exact: true }).waitFor();
    } finally {
      await context.close();
    }
  }
});

test('cloud enrollment surfaces errors and stops polling', async () => {
  {
    const { context, page } = await open('/settings', { scenario: 'cloud-unenrolled' });
    try {
      await phase(page, 'ready');
      await page.getByRole('button', { name: 'Turn on remote access' }).click();
      await page.getByText('Waiting for browser approval').waitFor();
      await page.evaluate(() =>
        window.__whaleReinHubMock.setEnrollmentState('error', 'Approval was denied at the console.')
      );
      await page.getByText('Approval was denied at the console.').waitFor({ timeout: 8000 });
      const text = await bodyText(page);
      contains(text, 'Try again.');
      await remoteState(page, 'Setup needed');
      const polls = await callCount(page, 'cloud_enrollment_status');
      await page.waitForTimeout(2000);
      assert.equal(
        await callCount(page, 'cloud_enrollment_status'),
        polls,
        'enrollment polling stops after an error'
      );
    } finally {
      await context.close();
    }
  }

  {
    const { context, page } = await open('/settings', { scenario: 'enrollment-error' });
    try {
      await phase(page, 'ready');
      await page.getByRole('button', { name: 'Turn on remote access' }).click();
      await page
        .getByText('Cloud setup is not available in this Hub build.', { exact: false })
        .waitFor({ timeout: 8000 });
      assert.equal(await page.getByRole('button', { name: 'Open approval page' }).count(), 0);
      await remoteState(page, 'Setup needed');
    } finally {
      await context.close();
    }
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

test('pairing a device opens the existing pairing window', async () => {
  const { context, page } = await open('/settings');
  try {
    await phase(page, 'ready');
    const devices = await bodyText(page);
    contains(devices, 'This Mac is ready. Pair a device to connect.');
    contains(devices, 'Pair a phone or another computer');
    await page.getByRole('button', { name: 'Pair a device' }).click();
    await callFor(page, 'open_pairing_window');
    await phase(page, 'waiting');
  } finally {
    await context.close();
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

      await page.getByRole('button', { name: /Theme: System/ }).click();
      assert.deepEqual(await read(), { theme: 'light', canvas: '#f5f5f5' });

      await page.getByRole('button', { name: /Theme: Light/ }).click();
      assert.deepEqual(await read(), { theme: 'dark', canvas: '#202020' });

      await page.getByRole('button', { name: /Theme: Dark/ }).click();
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

test('theme_button_visible_label_is_part_of_its_accessible_name', async () => {
  const { context, page } = await open('/settings');
  try {
    await phase(page, 'ready');
    const button = page.getByRole('button', { name: /^Theme: System\./ });
    assert.equal(await button.count(), 1);
    const { visible, accessibleName } = await button.evaluate((element) => ({
      visible: element.textContent?.trim() ?? '',
      accessibleName: element.getAttribute('aria-label') ?? ''
    }));
    assert.equal(visible, 'Theme: System');
    assert.ok(
      accessibleName.includes(visible),
      `accessible name ${JSON.stringify(accessibleName)} must include ${JSON.stringify(visible)}`
    );
    assert.match(accessibleName, /Activate to change appearance/);
  } finally {
    await context.close();
  }
});

test('DSH exit refreshes the agent row while its runtime snapshot is still attached', async () => {
  const { context, page } = await open('/settings');
  try {
    await phase(page, 'ready');
    await page.getByRole('switch', { name: 'Show inactive agents' }).click();
    await page.evaluate(() => window.__whaleReinHubMock.setExternalPresence(true, false));
    const row = agentRow(page, 'DSH · External profile');
    await row.getByText('Ready', { exact: true }).waitFor();
    await page.evaluate(() => window.__whaleReinHubMock.setDshControlOffline());
    await row.getByText('Not running', { exact: true }).waitFor({ timeout: 3000 });
  } finally {
    await context.close();
  }
});

test('running DSH App Servers precede installed and missing profiles', async () => {
  const { context, page } = await open('/settings', { scenario: 'dsh-app-server-conflict' });
  try {
    await phase(page, 'ready');
    await agentRow(page, 'DSH · Archive').waitFor();
    assert.equal(
      await agentRow(page, 'DSH · Studio').locator('.agent-status').innerText(),
      'Running'
    );
    assert.equal(
      await agentRow(page, 'DSH · Work').locator('.agent-status').innerText(),
      'Conflict'
    );
    assert.equal(
      await agentRow(page, 'DSH · Archive').locator('.agent-status').innerText(),
      'Plugin required'
    );
    assert.deepEqual(await page.locator('li.agent h3').allTextContents(), [
      'DSH · Studio',
      'DSH · Work',
      'DSH · Archive'
    ]);
  } finally {
    await context.close();
  }
});

test('DSH App Server repair is offered only for conflicting plugins', async () => {
  const { context, page } = await open('/settings', { scenario: 'dsh-app-server-conflict' });
  try {
    await phase(page, 'ready');
    const pluginConflict = agentRow(page, 'DSH · Work');
    const processConflict = agentRow(page, 'DSH · Studio');
    const repair = pluginConflict.getByRole('button', { name: 'Repair DSH App Server' });
    await repair.waitFor();
    assert.equal(await agentSwitch(page, 'DSH · Work').isDisabled(), true);
    assert.equal(await agentSwitch(page, 'DSH · Studio').isDisabled(), true);
    await processConflict
      .getByText('Two DSH processes use this profile. Close one to continue.')
      .waitFor();
    assert.equal(
      await processConflict.getByRole('button', { name: 'Repair DSH App Server' }).count(),
      0
    );

    await repair.click();
    await waitForCall(page, 'apply_dsh_app_server', { id: 'dsh-plugin-conflict' });
    await pluginConflict.getByText('Restart this DSH profile to load the App Server').waitFor();
    assert.equal(await pluginConflict.locator('.agent-status').innerText(), 'Not running');
    assert.equal(await agentSwitch(page, 'DSH · Work').isDisabled(), true);
    assert.equal(await callCount(page, 'set_source_remote_enabled'), 0);
  } finally {
    await context.close();
  }
});

test('settings copy stays in the owner language', async () => {
  const forbidden = [
    /\battach(?:ed|ment|ing|es)?\b/i,
    /\binstall(?:ed|ing|s)?\b/i,
    /\bshar(?:e|ed|ing)\b/i,
    /\bLive\b/,
    /Needs DSH plugin/i,
    /\bsources?\b/i,
    /\binstances?\b/i,
    /\benrol(?:l(?:ed|ing|ment))?\b/i,
    /\bchecked\b/i,
    /\bprotocol\b/i,
    /\bauthority\b/i,
    /\bbackend\b/i
  ];

  for (const scenario of [
    'default',
    'cloud',
    'cloud-unenrolled',
    'cloud-restart',
    'needsSetupRestart',
    'inactive',
    'empty',
    'unconfigured',
    'unavailable',
    'degraded',
    'offline',
    'ready',
    'off',
    'notRunning',
    'needsSetup',
    'needsRestart',
    'unsupported',
    'error'
  ]) {
    const { context, page } = await open('/settings', { scenario });
    try {
      await phase(page, 'ready');
      const text = await bodyText(page);
      for (const pattern of forbidden) {
        assert.ok(!pattern.test(text), `${scenario} settings rendered ${pattern}`);
      }
      assert.equal(await page.getByRole('button', { name: /attach|install/i }).count(), 0);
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
    { path: '/settings', scenario: 'cloud-restart' },
    { path: '/settings', scenario: 'network-error' },
    { path: '/settings', scenario: 'error' },
    { path: '/settings', scenario: 'unavailable' },
    { path: '/pairing', pairing: 'error' }
  ]) {
    const { context, page } = await open(target.path, target);
    try {
      await phase(
        page,
        target.path === '/settings'
          ? target.scenario === 'network-error'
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

test('the runtime snapshot is the only status surface', async () => {
  const { context, page } = await open('/settings');
  try {
    await phase(page, 'ready');
    await callFor(page, 'runtime_snapshot');
    assert.equal(
      await callCount(page, 'hub_status'),
      0,
      'the legacy hub_status command is never called'
    );
    excludes(await bodyText(page), '127.0.0.1:39471');

    await page.getByText('Advanced', { exact: true }).click();
    await page.getByText('Host ID', { exact: true }).waitFor();
    await page.getByText('127.0.0.1:39471', { exact: true }).first().waitFor();
    const advanced = await bodyText(page);
    contains(advanced, 'WhaleRein Hub 0.1.0');
    contains(advanced, 'debug · aarch64-macos');
    contains(advanced, '2h 5m');
    contains(advanced, 'Schema');
    contains(advanced, '1');
    contains(advanced, 'Open channels');
    contains(advanced, 'Active watches');
    contains(advanced, '2 of 2');
    assert.equal(
      await callCount(page, 'hub_status'),
      0,
      'opening Advanced does not fall back to hub_status'
    );
  } finally {
    await context.close();
  }
});

test('a degraded Cloud connection is reported as degraded, not healthy', async () => {
  const { context, page } = await open('/settings', { scenario: 'degraded' });
  try {
    await phase(page, 'ready');
    await remoteState(page, 'Degraded');
    const text = await bodyText(page);
    contains(text, 'The Cloud connection is degraded.');
    contains(text, 'Cloud connection is degraded');
    contains(text, 'The Cloud link is retrying');
    contains(text, 'cloud_link_degraded');
    assert.equal(
      await page.locator('.remote-state').getAttribute('data-state'),
      'degraded',
      'the runtime cloud state drives the remote access presentation'
    );

    await page.evaluate(() => window.__whaleReinHubMock.setCloudState('ready'));
    await page.getByRole('button', { name: 'Refresh agents' }).click();
    await remoteState(page, 'On');
    excludes(await bodyText(page), 'cloud_link_degraded');
  } finally {
    await context.close();
  }
});

test('cloud_failure_notice_clears_when_the_link_recovers', async () => {
  const { context, page } = await open('/settings', { scenario: 'degraded' });
  try {
    await phase(page, 'ready');
    await remoteState(page, 'Degraded');
    assert.equal(
      await page.locator('.remote-card .wr-notice').count(),
      1,
      'a live degraded link renders its failure notice'
    );

    // A recovered link can still carry the previous failure in last_error.
    await page.evaluate(() =>
      window.__whaleReinHubMock.setCloudState('ready', 'The Cloud link stopped earlier.')
    );
    await page.getByRole('button', { name: 'Refresh agents' }).click();
    await remoteState(page, 'On');
    assert.equal(
      await page.locator('.remote-card .wr-notice').count(),
      0,
      'a recovered link renders no failure notice'
    );
    const text = await bodyText(page);
    excludes(text, 'Cloud connection stopped');
    excludes(text, 'The Cloud link stopped earlier.');
  } finally {
    await context.close();
  }
});

test('an offline agent reported by the snapshot keeps its switch state', async () => {
  const { context, page } = await open('/settings', { scenario: 'offline' });
  try {
    await phase(page, 'ready');
    await page.getByRole('switch', { name: 'Show inactive agents' }).click();
    const row = agentRow(page, 'Codex · Studio Mac');
    await row.getByText('Not running', { exact: true }).waitFor();
    contains(await row.innerText(), 'Remote control is on, but this agent is not running.');
    assert.equal(
      await agentSwitch(page, 'Codex · Studio Mac').getAttribute('aria-checked'),
      'true'
    );
    assert.equal(await agentSwitch(page, 'Codex · Studio Mac').isDisabled(), false);
    await remoteState(page, 'On');
  } finally {
    await context.close();
  }
});

test('recent snapshot errors stay inside Advanced and are redacted', async () => {
  const { context, page } = await open('/settings', { scenario: 'errors' });
  try {
    await phase(page, 'ready');
    excludes(await bodyText(page), 'store_write_failed');
    excludes(await bodyText(page), 'abc123');

    await page.getByText('Advanced', { exact: true }).click();
    await page.getByText('Recent errors', { exact: true }).waitFor();
    const text = await bodyText(page);
    contains(text, 'store_write_failed');
    contains(text, 'transport_stopped');
    contains(text, 'adapter_attach_failed');
    contains(text, 'Storage');
    contains(text, 'Relay');
    contains(text, 'Agent');
    contains(text, 'Trace');
    contains(text, '[redacted credential]');
    excludes(text, 'abc123');
    excludes(text, 'token=');
  } finally {
    await context.close();
  }
});

test('an unrepresentable error timestamp is reported instead of crashing', async () => {
  const { context, page } = await open('/settings', { scenario: 'errors' });
  try {
    await phase(page, 'ready');
    await page.getByText('Advanced', { exact: true }).click();
    await page.getByText('Recent errors', { exact: true }).waitFor();
    await page.getByText('clock_unrepresentable', { exact: true }).waitFor();
    const text = await bodyText(page);
    contains(text, 'Not reported');
    excludes(text, 'Invalid Date');
  } finally {
    await context.close();
  }
});

test('the diagnostics endpoint is Advanced-only and has a copy action', async () => {
  const { context, page } = await open('/settings');
  try {
    await phase(page, 'ready');
    assert.equal(
      await callCount(page, 'diagnostics_endpoint'),
      0,
      'the endpoint is not requested before Advanced opens'
    );
    excludes(await bodyText(page), '127.0.0.1:39471');

    await page.getByText('Advanced', { exact: true }).click();
    await page.getByText('127.0.0.1:39471', { exact: true }).first().waitFor();
    await callFor(page, 'diagnostics_endpoint');
    excludes(await bodyText(page), 'localhost');

    await page.evaluate(() => {
      window.__copied = '';
      Object.defineProperty(navigator, 'clipboard', {
        configurable: true,
        value: {
          writeText: async (value) => {
            window.__copied = value;
          }
        }
      });
    });
    const copy = page.getByRole('button', { name: 'Copy diagnostics address' });
    await copy.click();
    await page.waitForFunction(() => window.__copied === '127.0.0.1:39471');
    assert.equal(await copy.innerText(), 'Copied');

    await page.locator('.advanced-summary').click();
    await page.waitForFunction(() => !document.body.innerHTML.includes('127.0.0.1:39471'), null, {
      timeout: 8000
    });
    assert.equal(await page.getByRole('button', { name: 'Copy diagnostics address' }).count(), 0);
  } finally {
    await context.close();
  }
});

test('a missing diagnostics listener is explained without a copy action', async () => {
  const { context, page } = await open('/settings', { scenario: 'no-diagnostics' });
  try {
    await phase(page, 'ready');
    await page.getByText('Advanced', { exact: true }).click();
    await page.getByText('Recent errors', { exact: true }).waitFor();
    contains(await bodyText(page), 'The diagnostics listener is not running.');
    assert.equal(await page.getByRole('button', { name: 'Copy diagnostics address' }).count(), 0);
  } finally {
    await context.close();
  }
});

test('capture AC-04 screenshots for both windows', async () => {
  const shots = [];

  for (const theme of ['light', 'dark']) {
    const { context, page } = await open('/settings', {
      theme,
      viewport: { width: 440, height: 820 }
    });
    try {
      await phase(page, 'ready');
      await remoteState(page, 'On');
      await page.evaluate(() => document.activeElement?.blur());
      shots.push({
        file: await capture(page, `settings-${theme}.png`),
        route: '#/settings',
        theme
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
      await remoteState(page, 'On');
      contains(await bodyText(page), 'Connected through WhaleRein Cloud · Production');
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
    const { context, page } = await open('/settings', {
      scenario: 'cloud-restart',
      theme: 'light',
      viewport: { width: 440, height: 820 }
    });
    try {
      await phase(page, 'ready');
      await remoteState(page, 'Restart needed');
      await page.evaluate(() => document.activeElement?.blur());
      shots.push({
        file: await capture(page, 'settings-restart.png'),
        route: '#/settings',
        scenario: 'cloud-restart',
        theme: 'light'
      });
    } finally {
      await context.close();
    }
  }

  {
    const { context, page } = await open('/settings', {
      scenario: 'cloud-unenrolled',
      theme: 'light',
      viewport: { width: 440, height: 820 }
    });
    try {
      await phase(page, 'ready');
      await remoteState(page, 'Setup needed');
      await page.evaluate(() => document.activeElement?.blur());
      shots.push({
        file: await capture(page, 'settings-setup.png'),
        route: '#/settings',
        scenario: 'cloud-unenrolled',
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

test('disabled_cloud_does_not_render_remote_access_on', async () => {
  // A Cloud-selected Hub whose relay transport failed must read Error, not On.
  const { context, page } = await open('/settings', { scenario: 'cloud-disabled' });
  try {
    await phase(page, 'ready');
    await remoteState(page, 'Error');
    const text = await bodyText(page);
    assert.notEqual(await page.locator('.remote-state').innerText(), 'On');
    contains(text, 'Cloud connection stopped');
    contains(text, 'The relay transport could not start');
    contains(text, 'Relay · transport_configuration_failed');
    excludes(text, 'Devices can use your WhaleRein Cloud account.');
  } finally {
    await context.close();
  }
});

test('host_transport_pseudo_source_is_not_merged_as_an_agent', async () => {
  // The runtime snapshot adds product="host" for transport-owned channels and
  // watches. It is not an agent: it must not add a row or inflate the counts.
  const { context, page } = await open('/settings', { scenario: 'host-source' });
  try {
    await phase(page, 'ready');
    let text = await bodyText(page);
    contains(text, '4 of 8 agents');
    assert.equal(await page.locator('li.agent').count(), 4);
    assert.equal(
      await page.locator('li.agent').filter({ hasText: 'Host' }).count(),
      0,
      'the Host pseudo-source never renders as an agent row'
    );

    await page.getByRole('switch', { name: 'Show inactive agents' }).click();
    await page.waitForFunction(() => document.querySelectorAll('li.agent').length === 8);
    text = await bodyText(page);
    contains(text, '8 agents');
    assert.equal(
      await page.locator('li.agent').filter({ hasText: 'Host' }).count(),
      0,
      'the Host pseudo-source stays out of the expanded list too'
    );
  } finally {
    await context.close();
  }
});

test('an Agent with unstable identity shows the local resolution action', async () => {
  const { context, page } = await open('/settings', { scenario: 'identity-unstable' });
  try {
    await phase(page, 'ready');
    const row = agentRow(page, 'Codex · Work');
    await row.getByText('Identity needs setup', { exact: true }).waitFor();
    contains(
      await row.innerText(),
      'Open the Agent with a durable profile before enabling remote control.'
    );
    assert.equal(await agentSwitch(page, 'Codex · Work').isDisabled(), true);
  } finally {
    await context.close();
  }
});

test('owner can inspect Agent details and disconnect and revoke individual devices', async () => {
  const { context, page } = await open('/settings', { owner: 'devices' });
  try {
    await phase(page, 'ready');
    contains(await bodyText(page), '1 Hub · 2 agents · 2 devices connected');
    await page.getByRole('heading', { name: 'DSH · web', exact: true }).waitFor();
    await page.getByRole('heading', { name: 'Codex · Studio Mac', exact: true }).waitFor();
    excludes(await bodyText(page), ':3080');
    const connections = page.getByRole('heading', { name: 'Connections', exact: true });
    await connections.waitFor({ state: 'visible' });
    const phone = page.getByRole('heading', { name: 'Work phone', exact: true, level: 3 });
    const tablet = page.getByRole('heading', { name: 'Studio tablet', exact: true, level: 3 });
    await phone.waitFor({ state: 'visible' });
    await tablet.waitFor({ state: 'visible' });
    contains(await phone.locator('..').innerText(), 'Watches\n2');

    const details = page.getByLabel(/Agent details for /).first();
    await details.click();
    const detailPanel = details.locator('..');
    await detailPanel.getByText('incarnation-1', { exact: true }).waitFor();
    contains(await detailPanel.innerText(), 'Agent ID');
    contains(await detailPanel.innerText(), 'Current incarnation');

    await page.getByRole('button', { name: 'Disconnect Work phone' }).click();
    await page
      .getByRole('alertdialog')
      .getByRole('button', { name: 'Disconnect', exact: true })
      .click();
    await phone.waitFor({ state: 'detached' });
    await tablet.waitFor({ state: 'visible' });
    await waitForCall(page, 'disconnect_device', { deviceId: 'phone-1' });

    await page.getByRole('button', { name: 'Revoke access for Studio tablet' }).click();
    await page
      .getByRole('alertdialog')
      .getByRole('button', { name: 'Revoke access', exact: true })
      .click();
    await tablet.waitFor({ state: 'detached' });
    await page.getByText('Revoked', { exact: true }).waitFor();
    await waitForCall(page, 'revoke_device', { deviceId: 'tablet-2' });
  } finally {
    await context.close();
  }
});

test('Agent and device changes appear automatically even when discovery fails', async () => {
  const { context, page } = await open('/settings', { owner: 'devices' });
  try {
    await phase(page, 'ready');
    const agent = page.getByRole('heading', { name: 'DSH · External profile', exact: true });
    const device = page.getByRole('heading', { name: 'External device', exact: true });
    await page.evaluate(() => {
      window.__whaleReinHubMock.setDiscoveryFailure(true);
      window.__whaleReinHubMock.setExternalPresence(true, true);
    });
    await device.waitFor({ timeout: 2300 });
    assert.equal(await agent.count(), 0);

    await page.evaluate(() => window.__whaleReinHubMock.setDiscoveryFailure(false));
    await agent.waitFor({ timeout: 2300 });
    await page.evaluate(() => window.__whaleReinHubMock.setExternalPresence(false, false));
    await agent.waitFor({ state: 'detached', timeout: 2300 });
    await device.waitFor({ state: 'detached', timeout: 2300 });
  } finally {
    await context.close();
  }
});

test('owner approval appears after FINISH and confirms the paired device', async () => {
  const { context, page } = await open('/pairing', { owner: 'devices' });
  try {
    await phase(page, 'waiting');
    assert.equal(await page.getByRole('button', { name: 'Approve', exact: true }).count(), 0);
    await page.evaluate(() => window.__whaleReinHubMock.finishPairingClaim());
    const request = page.getByRole('region', { name: 'Pairing request from New phone' });
    await request.waitFor();
    contains(await request.innerText(), 'Device-reported name');
    contains(await request.innerText(), 'AABBCCDDEEFF0011');
    await request.getByRole('button', { name: 'Approve', exact: true }).click();
    await waitForCall(page, 'decide_pairing', { claimId: 'claim-1', approve: true });
    await phase(page, 'paired');
  } finally {
    await context.close();
  }
});
