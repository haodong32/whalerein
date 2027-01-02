import assert from 'node:assert/strict';
import { after, before, describe, test } from 'node:test';
import { expect } from '@playwright/test';
import { createSnapshotHarness } from './harness.mjs';

let harness;

const ENROLL_TOKEN = 'A'.repeat(43);
const HTTPS_ENROLL_CODE = `whalerein://enroll?v=1&access=${encodeURIComponent('https://access.example.test')}&token=${ENROLL_TOKEN}`;
const HTTP_ENROLL_CODE = `whalerein://enroll?v=1&access=${encodeURIComponent('http://192.168.1.20:8443')}&token=${ENROLL_TOKEN}`;

before(async () => {
  harness = await createSnapshotHarness();
});

after(async () => {
  await harness?.close();
});

async function withWindow(t, options, fn) {
  const { context, page } = await harness.openWindow(options);
  t.after(async () => {
    await context.close();
  });
  return fn(page);
}

async function openEnrollModal(page) {
  await page.getByRole('button', { name: 'Connect self-hosted server…', exact: true }).click();
  const dialog = page.getByRole('dialog');
  await expect(dialog.getByRole('heading', { name: 'Connect a self-hosted server' })).toBeVisible();
  return dialog;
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

// Every enrollment baseline that shows the dialog must keep its title, Close
// control and primary actions fully inside the dialog and the viewport.
async function assertEnrollDialogChrome(page, dialog, labels) {
  const viewport = await viewportBox(page);
  const dialogBox = await boxOf(dialog);
  assertBoxInside(dialogBox, viewport, 'enrollment dialog');
  for (const [label, locator] of [
    ['dialog title', dialog.getByRole('heading', { name: 'Connect a self-hosted server' })],
    ['dialog Close', dialog.getByRole('button', { name: 'Close' })]
  ]) {
    const box = await boxOf(locator);
    assertBoxInside(box, dialogBox, `${label} inside dialog`);
    assertBoxInside(box, viewport, `${label} in viewport`);
  }
  for (const label of labels) {
    const action = dialog.getByRole('button', { name: label, exact: true });
    await expect(action).toBeVisible();
    const box = await boxOf(action);
    assertBoxInside(box, dialogBox, `${label} inside dialog`);
    assertBoxInside(box, viewport, `${label} in viewport`);
  }
  return { dialogBox, viewport };
}

async function assertFailedEnrollStepVisible(page, dialog, stepId) {
  const failed = dialog.locator(`.enroll-step[data-step="${stepId}"]`);
  await expect(failed).toHaveAttribute('data-status', 'failed');
  const { dialogBox, viewport } = await assertEnrollDialogChrome(page, dialog, [
    'Connect and verify',
    'Cancel'
  ]);
  const failedBox = await boxOf(failed);
  assertBoxInside(failedBox, dialogBox, `failed ${stepId} step inside dialog`);
  assertBoxInside(failedBox, viewport, `failed ${stepId} step in viewport`);
  for (const part of ['.enroll-step-message', '.enroll-step-hint']) {
    const line = failed.locator(part);
    assertBoxInside(await boxOf(line), dialogBox, `failed ${stepId} ${part} inside dialog`);
    assertBoxInside(await boxOf(line), viewport, `failed ${stepId} ${part} in viewport`);
  }
  return failed;
}

describe('hub-01-settings', () => {
  const settingsScreens = [
    {
      state: 'loading',
      scenario: 'loading',
      wait: async (p) => expect(p.getByText('Loading Hub…')).toBeVisible()
    },
    {
      state: 'startup-error',
      scenario: 'startup-error',
      wait: async (p) => expect(p.getByText(/state directory is unavailable/i)).toBeVisible()
    },
    {
      state: 'cloud-signed-out',
      scenario: 'signed-out',
      wait: async (p) =>
        expect(p.getByRole('button', { name: 'Sign in with browser' })).toBeVisible()
    },
    {
      state: 'cloud-sign-in-error',
      scenario: 'sign-in-error',
      wait: async (p) => {
        const signIn = p.getByRole('button', { name: 'Sign in with browser' });
        await expect(signIn).toBeVisible();
        // This baseline must depict the provider failure, not merely the
        // signed-out button before sign-in has been attempted.
        await signIn.click();
        await expect(p.getByText('Sign-in timed out. Try again.')).toBeVisible();
      }
    },
    {
      state: 'cloud-session-expired',
      scenario: 'session-expired',
      wait: async (p) => expect(p.getByText('Session expired')).toBeVisible()
    },
    {
      state: 'cloud-ready',
      scenario: 'cloud',
      owner: 'devices',
      wait: async (p) => expect(p.getByText('operator@example.test')).toBeVisible()
    },
    {
      state: 'cloud-connecting',
      scenario: 'connecting',
      wait: async (p) => expect(p.getByText('Connecting…')).toBeVisible()
    },
    {
      state: 'cloud-degraded',
      scenario: 'degraded',
      wait: async (p) => expect(p.getByText('Reconnecting…')).toBeVisible()
    },
    {
      state: 'cloud-relay-offline',
      scenario: 'cloud-disabled',
      wait: async (p) => expect(p.getByText('Relay offline')).toBeVisible()
    },
    {
      state: 'cloud-debug-env',
      scenario: 'cloud',
      debug: true,
      wait: async (p) => expect(p.getByLabel('Cloud environment')).toBeVisible()
    },
    {
      state: 'cloud-preview-env',
      scenario: 'cloud',
      channel: 'preview',
      wait: async (p) => expect(p.getByText('PREVIEW', { exact: true })).toBeVisible()
    },
    {
      state: 'cloud-discovery-error',
      scenario: 'discovery-error',
      wait: async (p) => expect(p.getByRole('button', { name: 'Retry' })).toBeVisible()
    },
    {
      state: 'standalone-unset',
      scenario: 'standalone-unset',
      wait: async (p) => expect(p.getByText('No self-hosted server connected')).toBeVisible()
    },
    {
      state: 'standalone-unset-error',
      scenario: 'standalone-unset-error',
      wait: async (p) => expect(p.getByText(/service settings are missing/i)).toBeVisible()
    },
    {
      state: 'standalone-connected',
      scenario: 'standalone',
      owner: 'devices',
      wait: async (p) => expect(p.getByRole('button', { name: 'Pair new device' })).toBeVisible()
    },
    {
      state: 'standalone-error',
      scenario: 'standalone-error',
      wait: async (p) => expect(p.getByText(/configuration could not be read/i)).toBeVisible()
    },
    {
      state: 'standalone-legacy',
      scenario: 'standalone-legacy',
      wait: async (p) => expect(p.getByText('Older relay configuration')).toBeVisible()
    },
    {
      state: 'empty-agents',
      scenario: 'empty',
      wait: async (p) => expect(p.getByText('No local agents found.')).toBeVisible()
    }
  ];

  for (const spec of settingsScreens) {
    test(`settings/${spec.state}`, async (t) => {
      await withWindow(
        t,
        {
          route: '/settings',
          width: 520,
          height: 580,
          scenario: spec.scenario,
          owner: spec.owner,
          debug: spec.debug,
          channel: spec.channel
        },
        async (page) => {
          await spec.wait(page);
          await harness.assertSnapshot({
            page,
            bucket: 'hub-01-settings',
            kind: 'screen',
            component: 'settings',
            state: spec.state,
            variant: 'desktop_light',
            testName: `hub-01-settings/settings/${spec.state}`
          });
        }
      );
    });
  }

  test('settings/cloud-waiting', async (t) => {
    await withWindow(
      t,
      { route: '/settings', width: 520, height: 580, scenario: 'signed-out' },
      async (page) => {
        await page.getByRole('button', { name: 'Sign in with browser' }).click();
        await expect(page.getByText('Continue in your browser')).toBeVisible();
        await harness.assertSnapshot({
          page,
          bucket: 'hub-01-settings',
          kind: 'screen',
          component: 'settings',
          state: 'cloud-waiting',
          variant: 'desktop_light',
          testName: 'hub-01-settings/settings/cloud-waiting'
        });
      }
    );
  });

  test('settings/closed-window', async (t) => {
    await withWindow(
      t,
      { route: '/settings', width: 520, height: 580, scenario: 'cloud' },
      async (page) => {
        await expect(pText(page, 'operator@example.test')).toBeVisible();
        await page.evaluate(() => {
          window.dispatchEvent(new CustomEvent('whalerein:hub-window-closed'));
        });
        await expect(page.getByText('This window is closed')).toBeVisible();
        await harness.assertSnapshot({
          page,
          bucket: 'hub-01-settings',
          kind: 'screen',
          component: 'settings',
          state: 'closed-window',
          variant: 'desktop_light',
          testName: 'hub-01-settings/settings/closed-window'
        });
      }
    );
  });

  // Orthogonal variants: Dark + Narrow (360px)
  test('settings/cloud-ready__desktop_dark', async (t) => {
    await withWindow(
      t,
      {
        route: '/settings',
        width: 520,
        height: 580,
        colorScheme: 'dark',
        scenario: 'cloud',
        owner: 'devices'
      },
      async (page) => {
        await expect(page.getByText('operator@example.test')).toBeVisible();
        await harness.assertSnapshot({
          page,
          bucket: 'hub-01-settings',
          kind: 'screen',
          component: 'settings',
          state: 'cloud-ready',
          variant: 'desktop_dark',
          testName: 'hub-01-settings/settings/cloud-ready__desktop_dark'
        });
      }
    );
  });

  test('settings/standalone-connected__desktop_dark', async (t) => {
    await withWindow(
      t,
      {
        route: '/settings',
        width: 520,
        height: 580,
        colorScheme: 'dark',
        scenario: 'standalone',
        owner: 'devices'
      },
      async (page) => {
        await expect(page.getByRole('button', { name: 'Pair new device' })).toBeVisible();
        await harness.assertSnapshot({
          page,
          bucket: 'hub-01-settings',
          kind: 'screen',
          component: 'settings',
          state: 'standalone-connected',
          variant: 'desktop_dark',
          testName: 'hub-01-settings/settings/standalone-connected__desktop_dark'
        });
      }
    );
  });

  test('settings/cloud-ready__narrow_light', async (t) => {
    await withWindow(
      t,
      { route: '/settings', width: 360, height: 580, scenario: 'cloud', owner: 'devices' },
      async (page) => {
        await expect(page.getByText('operator@example.test')).toBeVisible();
        await harness.assertSnapshot({
          page,
          bucket: 'hub-01-settings',
          kind: 'screen',
          component: 'settings',
          state: 'cloud-ready',
          variant: 'narrow_light',
          testName: 'hub-01-settings/settings/cloud-ready__narrow_light'
        });
      }
    );
  });

  // Component: SourceRow states
  const sourceRowStates = [
    { state: 'ready', scenario: 'ready', agentId: 'dsh_3080' },
    { state: 'off', scenario: 'off', agentId: 'dsh_3080' },
    { state: 'not-running', scenario: 'notRunning', agentId: 'codex_office' },
    { state: 'needs-setup', scenario: 'needsSetup', agentId: 'dsh_3080' },
    { state: 'needs-restart', scenario: 'needsRestart', agentId: 'dsh_3080' },
    { state: 'unsupported', scenario: 'unsupported', agentId: 'preview_agent' },
    { state: 'error', scenario: 'error', agentId: 'dsh_3080' },
    {
      state: 'identity-unstable',
      scenario: 'identity-unstable',
      agentId: 'unverified-codex-profile'
    },
    {
      state: 'dsh-plugin-conflict',
      scenario: 'dsh-app-server-conflict',
      agentId: 'dsh-plugin-conflict'
    },
    {
      state: 'dsh-plugin-missing',
      scenario: 'dsh-app-server-conflict',
      agentId: 'dsh-plugin-missing'
    }
  ];

  for (const spec of sourceRowStates) {
    test(`source-row/${spec.state}`, async (t) => {
      await withWindow(
        t,
        { route: '/settings', width: 520, height: 580, scenario: spec.scenario },
        async (page) => {
          const row = page.locator(`li.agent[data-agent-id="${spec.agentId}"]`);
          await expect(row).toBeVisible();
          await harness.assertSnapshot({
            page,
            locator: row,
            bucket: 'hub-01-settings',
            kind: 'component',
            component: 'source-row',
            state: spec.state,
            variant: 'desktop_light',
            testName: `hub-01-settings/source-row/${spec.state}`
          });
        }
      );
    });
  }

  // Component: OpenCode source rows. These use a dedicated fixture set, so
  // every existing DSH/Codex golden keeps its rows and pixels.
  const opencodeRowStates = [
    {
      state: 'opencode-installable',
      scenario: 'opencode-installable',
      agentId: 'opencode_setup',
      assert: async (row) => {
        await expect(row).toContainText('Plugin not installed');
        await expect(row.getByRole('img', { name: 'OpenCode' })).toBeVisible();
        await expect(
          row.getByRole('button', { name: 'Install OpenCode App Server for OpenCode' })
        ).toBeVisible();
        await expect(row.getByRole('switch')).toHaveCount(0);
      }
    },
    {
      state: 'opencode-update',
      scenario: 'opencode-update',
      agentId: 'opencode_whalerein',
      assert: async (row) => {
        await expect(row).toContainText('Plugin update required');
        await expect(
          row.getByRole('button', { name: 'Update OpenCode App Server for OpenCode · whalerein' })
        ).toBeVisible();
      }
    },
    {
      state: 'opencode-restart',
      scenario: 'opencode-restart',
      agentId: 'opencode_whalerein',
      assert: async (row) => {
        await expect(row).toContainText('Restart this OpenCode profile');
        await expect(row).toContainText(
          'Quit and reopen OpenCode to finish setup. Restarting WhaleRein Hub is not enough.'
        );
        await expect(row).not.toContainText('DSH');
      }
    },
    {
      state: 'opencode-ready',
      scenario: 'opencode-ready',
      agentId: 'opencode_whalerein',
      assert: async (row) => {
        await expect(row.getByRole('img', { name: 'OpenCode' })).toBeVisible();
        await expect(
          row.getByRole('switch', { name: 'Remote control for OpenCode · whalerein' })
        ).toBeChecked();
      }
    },
    {
      state: 'opencode-unsupported',
      scenario: 'opencode-unsupported',
      agentId: 'opencode_setup',
      assert: async (row) => {
        await expect(row).toContainText('OpenCode is not supported on this device.');
        await expect(row.getByRole('switch')).toBeDisabled();
      }
    },
    {
      state: 'opencode-not-installed',
      scenario: 'opencode-not-installed',
      agentId: 'opencode_setup',
      assert: async (row) => {
        await expect(row).toContainText('OpenCode is not installed on this device.');
      }
    }
  ];

  for (const spec of opencodeRowStates) {
    test(`source-row/${spec.state}`, async (t) => {
      await withWindow(
        t,
        { route: '/settings', width: 520, height: 580, scenario: spec.scenario },
        async (page) => {
          const row = page.locator(`li.agent[data-agent-id="${spec.agentId}"]`);
          await expect(row).toBeVisible();
          await spec.assert(row);
          await harness.assertSnapshot({
            page,
            locator: row,
            bucket: 'hub-01-settings',
            kind: 'component',
            component: 'source-row',
            state: spec.state,
            variant: 'desktop_light',
            testName: `hub-01-settings/source-row/${spec.state}`
          });
        }
      );
    });
  }

  // Component: ACP source rows. The `acp` product key is shared by the
  // first-class Antigravity agent and user-configured ACP agents, so these
  // goldens pin the per-row mark: Antigravity only for the Antigravity row.
  const acpRowStates = [
    {
      state: 'acp-ready',
      scenario: 'acp-ready',
      agentId: 'acp_antigravity',
      assert: async (row) => {
        await expect(row.getByRole('img', { name: 'Antigravity' })).toBeVisible();
        await expect(
          row.getByRole('switch', { name: 'Remote control for Antigravity' })
        ).toBeChecked();
      }
    },
    {
      state: 'acp-off',
      scenario: 'acp-off',
      agentId: 'acp_antigravity',
      assert: async (row) => {
        await expect(row.getByRole('img', { name: 'Antigravity' })).toBeVisible();
        await expect(
          row.getByRole('switch', { name: 'Remote control for Antigravity' })
        ).not.toBeChecked();
      }
    },
    {
      state: 'acp-custom',
      scenario: 'acp-custom',
      agentId: 'acp_gemini',
      assert: async (row) => {
        await expect(row.getByRole('img', { name: 'ACP' })).toBeVisible();
        await expect(row.getByRole('img', { name: 'Antigravity' })).toHaveCount(0);
        await expect(
          row.getByRole('switch', { name: 'Remote control for Gemini CLI' })
        ).toBeChecked();
      }
    }
  ];

  for (const spec of acpRowStates) {
    test(`source-row/${spec.state}`, async (t) => {
      await withWindow(
        t,
        { route: '/settings', width: 520, height: 580, scenario: spec.scenario },
        async (page) => {
          const row = page.locator(`li.agent[data-agent-id="${spec.agentId}"]`);
          await expect(row).toBeVisible();
          await spec.assert(row);
          await harness.assertSnapshot({
            page,
            locator: row,
            bucket: 'hub-01-settings',
            kind: 'component',
            component: 'source-row',
            state: spec.state,
            variant: 'desktop_light',
            testName: `hub-01-settings/source-row/${spec.state}`
          });
        }
      );
    });
  }

  test('source-row/acp-ready__desktop_dark', async (t) => {
    await withWindow(
      t,
      {
        route: '/settings',
        width: 520,
        height: 580,
        colorScheme: 'dark',
        scenario: 'acp-ready'
      },
      async (page) => {
        const row = page.locator('li.agent[data-agent-id="acp_antigravity"]');
        await expect(row).toBeVisible();
        await harness.assertSnapshot({
          page,
          locator: row,
          bucket: 'hub-01-settings',
          kind: 'component',
          component: 'source-row',
          state: 'acp-ready',
          variant: 'desktop_dark',
          testName: 'hub-01-settings/source-row/acp-ready__desktop_dark'
        });
      }
    );
  });

  test('source-row/opencode-ready__desktop_dark', async (t) => {
    await withWindow(
      t,
      {
        route: '/settings',
        width: 520,
        height: 580,
        colorScheme: 'dark',
        scenario: 'opencode-ready'
      },
      async (page) => {
        const row = page.locator('li.agent[data-agent-id="opencode_whalerein"]');
        await expect(row).toBeVisible();
        await harness.assertSnapshot({
          page,
          locator: row,
          bucket: 'hub-01-settings',
          kind: 'component',
          component: 'source-row',
          state: 'opencode-ready',
          variant: 'desktop_dark',
          testName: 'hub-01-settings/source-row/opencode-ready__desktop_dark'
        });
      }
    );
  });

  test('sources/opencode-mixed', async (t) => {
    await withWindow(
      t,
      { route: '/settings', width: 520, height: 580, scenario: 'opencode-mixed' },
      async (page) => {
        await expect(page.locator('li.agent')).toHaveCount(5);
        await expect(page.getByText('OpenCode · whalerein').first()).toBeVisible();
        await expect(page.getByText('DSH · web · :3080')).toBeVisible();
        await expect(page.getByText('Codex · Studio Mac')).toBeVisible();
        await expect(
          page.getByRole('button', { name: 'Install OpenCode App Server for OpenCode' })
        ).toBeVisible();
        await harness.assertSnapshot({
          page,
          bucket: 'hub-01-settings',
          kind: 'screen',
          component: 'settings',
          state: 'opencode-mixed',
          variant: 'desktop_light',
          testName: 'hub-01-settings/sources/opencode-mixed'
        });
      }
    );
  });

  test('source-row/details-expanded', async (t) => {
    await withWindow(
      t,
      { route: '/settings', width: 520, height: 580, scenario: 'cloud', owner: 'devices' },
      async (page) => {
        const row = page.locator('li.agent').first();
        await expect(row).toBeVisible();
        await row.locator('button.agent-disclosure').click();
        await expect(row.locator('.agent-details')).toBeVisible();
        await harness.assertSnapshot({
          page,
          locator: row,
          bucket: 'hub-01-settings',
          kind: 'component',
          component: 'source-row',
          state: 'details-expanded',
          variant: 'desktop_light',
          testName: 'hub-01-settings/source-row/details-expanded'
        });
      }
    );
  });

  test('source-row/codex-off', async (t) => {
    await withWindow(
      t,
      { route: '/settings', width: 520, height: 580, scenario: 'codex-local' },
      async (page) => {
        const row = page.locator('li.agent[data-agent-id="codex-local"]');
        await expect(row).toBeVisible();
        await expect(
          row.getByRole('switch', { name: 'Remote control for Codex · Local' })
        ).toBeVisible();
        await expect(row.getByRole('button', { name: 'Connect Codex' })).toHaveCount(0);
        await harness.assertSnapshot({
          page,
          locator: row,
          bucket: 'hub-01-settings',
          kind: 'component',
          component: 'source-row',
          state: 'codex-off',
          variant: 'desktop_light',
          testName: 'hub-01-settings/source-row/codex-off'
        });
      }
    );
  });

  test('source-row/ready__desktop_dark', async (t) => {
    await withWindow(
      t,
      { route: '/settings', width: 520, height: 580, colorScheme: 'dark', scenario: 'ready' },
      async (page) => {
        const row = page.locator('li.agent[data-agent-id="codex_studio"]');
        await expect(row).toBeVisible();
        await harness.assertSnapshot({
          page,
          locator: row,
          bucket: 'hub-01-settings',
          kind: 'component',
          component: 'source-row',
          state: 'ready',
          variant: 'desktop_dark',
          testName: 'hub-01-settings/source-row/ready__desktop_dark'
        });
      }
    );
  });

  test('source-row/context-menu', async (t) => {
    await withWindow(
      t,
      { route: '/settings', width: 520, height: 580, scenario: 'cloud', owner: 'devices' },
      async (page) => {
        const row = page.locator('li.agent').first();
        await expect(row).toBeVisible();
        await row.click({ button: 'right' });
        await expect(page.getByRole('menuitem', { name: 'Copy Agent ID' })).toBeVisible();
        // The floating menu and both items must stay fully inside the window,
        // not bleed past its right edge where the radius and border are cut.
        const menu = page.locator('.wr-menu');
        await expect(menu).toBeVisible();
        const viewport = await viewportBox(page);
        const menuBox = await boxOf(menu);
        assertBoxInside(menuBox, viewport, 'context menu');
        const items = page.getByRole('menuitem');
        const count = await items.count();
        assert.ok(count >= 2, 'both agent context menu items should render');
        for (let index = 0; index < count; index += 1) {
          const itemBox = await boxOf(items.nth(index));
          assertBoxInside(itemBox, menuBox, `context menu item ${index} inside menu`);
          assertBoxInside(itemBox, viewport, `context menu item ${index} in viewport`);
        }
        await harness.assertSnapshot({
          page,
          bucket: 'hub-01-settings',
          kind: 'component',
          component: 'source-row',
          state: 'context-menu',
          variant: 'desktop_light',
          fullPage: false,
          blurFocus: false,
          testName: 'hub-01-settings/source-row/context-menu'
        });
      }
    );
  });

  test('source-row/plugin-details-expanded', async (t) => {
    await withWindow(
      t,
      { route: '/settings', width: 520, height: 580, scenario: 'dsh-ready' },
      async (page) => {
        const row = page.locator('li.agent[data-agent-id="dsh_3080"]');
        await expect(row).toBeVisible();
        await row.locator('button.agent-disclosure').click();
        await expect(row.locator('.agent-details')).toBeVisible();
        await expect(row.getByRole('button', { name: /Reinstall DSH plugin/i })).toBeVisible();
        await harness.assertSnapshot({
          page,
          locator: row,
          bucket: 'hub-01-settings',
          kind: 'component',
          component: 'source-row',
          state: 'plugin-details-expanded',
          variant: 'desktop_light',
          testName: 'hub-01-settings/source-row/plugin-details-expanded'
        });
      }
    );
  });

  test('source-row/plugin-context-menu', async (t) => {
    await withWindow(
      t,
      { route: '/settings', width: 520, height: 580, scenario: 'dsh-ready' },
      async (page) => {
        const row = page.locator('li.agent[data-agent-id="dsh_3080"]');
        await expect(row).toBeVisible();
        await row.click({ button: 'right' });
        await expect(page.getByRole('menuitem', { name: 'Reinstall plugin' })).toBeVisible();
        await harness.assertSnapshot({
          page,
          bucket: 'hub-01-settings',
          kind: 'component',
          component: 'source-row',
          state: 'plugin-context-menu',
          variant: 'desktop_light',
          fullPage: false,
          blurFocus: false,
          testName: 'hub-01-settings/source-row/plugin-context-menu'
        });
      }
    );
  });

  // Component: OwnerConnections
  test('owner-connections/empty', async (t) => {
    await withWindow(
      t,
      { route: '/settings', width: 520, height: 580, scenario: 'cloud' },
      async (page) => {
        const section = page.locator('section[aria-labelledby="devices-heading"]');
        await expect(section.getByText('No devices connected.')).toBeVisible();
        await harness.assertSnapshot({
          page,
          locator: section,
          bucket: 'hub-01-settings',
          kind: 'component',
          component: 'owner-connections',
          state: 'empty',
          variant: 'desktop_light',
          testName: 'hub-01-settings/owner-connections/empty'
        });
      }
    );
  });

  test('owner-connections/standalone-mixed', async (t) => {
    await withWindow(
      t,
      { route: '/settings', width: 520, height: 580, scenario: 'standalone', owner: 'devices' },
      async (page) => {
        const section = page.locator('section[aria-labelledby="devices-heading"]');
        await expect(section.locator('ul.device-list')).toBeVisible();
        await harness.assertSnapshot({
          page,
          locator: section,
          bucket: 'hub-01-settings',
          kind: 'component',
          component: 'owner-connections',
          state: 'standalone-mixed',
          variant: 'desktop_light',
          testName: 'hub-01-settings/owner-connections/standalone-mixed'
        });
      }
    );
  });
});

describe('hub-02-pairing', () => {
  test('pairing/loading', async (t) => {
    await withWindow(
      t,
      { route: '/pairing', width: 420, height: 480, scenario: 'loading' },
      async (page) => {
        await expect(page.getByText('Preparing pairing code…')).toBeVisible();
        await harness.assertSnapshot({
          page,
          bucket: 'hub-02-pairing',
          kind: 'screen',
          component: 'pairing',
          state: 'loading',
          variant: 'desktop_light',
          testName: 'hub-02-pairing/pairing/loading'
        });
      }
    );
  });

  test('pairing/waiting', async (t) => {
    await withWindow(
      t,
      { route: '/pairing', width: 420, height: 480, scenario: 'standalone' },
      async (page) => {
        await expect(page.locator('main[data-phase="waiting"]')).toBeVisible();
        await harness.assertSnapshot({
          page,
          bucket: 'hub-02-pairing',
          kind: 'screen',
          component: 'pairing',
          state: 'waiting',
          variant: 'desktop_light',
          testName: 'hub-02-pairing/pairing/waiting'
        });
      }
    );
  });

  test('pairing/waiting__desktop_dark', async (t) => {
    await withWindow(
      t,
      { route: '/pairing', width: 420, height: 480, colorScheme: 'dark', scenario: 'standalone' },
      async (page) => {
        await expect(page.locator('main[data-phase="waiting"]')).toBeVisible();
        await harness.assertSnapshot({
          page,
          bucket: 'hub-02-pairing',
          kind: 'screen',
          component: 'pairing',
          state: 'waiting',
          variant: 'desktop_dark',
          testName: 'hub-02-pairing/pairing/waiting__desktop_dark'
        });
      }
    );
  });

  // Orthogonal narrow variant: the native window is user-resizable down to the
  // shared 360px minimum width, so the compact card must also fit at 360x480.
  test('pairing/waiting__narrow_light', async (t) => {
    await withWindow(
      t,
      { route: '/pairing', width: 360, height: 480, scenario: 'standalone' },
      async (page) => {
        await expect(page.locator('main[data-phase="waiting"]')).toBeVisible();
        await expect(page.getByRole('img', { name: 'Pairing QR code' })).toBeVisible();
        await harness.assertSnapshot({
          page,
          bucket: 'hub-02-pairing',
          kind: 'screen',
          component: 'pairing',
          state: 'waiting',
          variant: 'narrow_light',
          testName: 'hub-02-pairing/pairing/waiting__narrow_light'
        });
      }
    );
  });

  for (const spec of [
    { state: 'expired', pairing: 'expired', phase: 'expired' },
    { state: 'error', pairing: 'error', phase: 'error' },
    { state: 'idle', pairing: 'idle', phase: 'idle' }
  ]) {
    test(`pairing/${spec.state}`, async (t) => {
      await withWindow(
        t,
        {
          route: '/pairing',
          width: 420,
          height: 480,
          scenario: 'standalone',
          pairing: spec.pairing
        },
        async (page) => {
          await expect(page.locator(`main[data-phase="${spec.phase}"]`)).toBeVisible();
          await harness.assertSnapshot({
            page,
            bucket: 'hub-02-pairing',
            kind: 'screen',
            component: 'pairing',
            state: spec.state,
            variant: 'desktop_light',
            testName: `hub-02-pairing/pairing/${spec.state}`
          });
        }
      );
    });
  }

  // The success state asserts the new device-name copy and the only control it
  // offers before the window auto-closes itself 1.2s later.
  test('pairing/paired', async (t) => {
    await withWindow(
      t,
      { route: '/pairing', width: 420, height: 480, scenario: 'standalone', pairing: 'paired' },
      async (page) => {
        await expect(page.locator('main[data-phase="paired"]')).toBeVisible();
        await expect(page.getByRole('heading', { name: 'Paired with New phone' })).toBeVisible();
        await expect(page.getByRole('button', { name: 'Pair another', exact: true })).toBeVisible();
        await harness.assertSnapshot({
          page,
          bucket: 'hub-02-pairing',
          kind: 'screen',
          component: 'pairing',
          state: 'paired',
          variant: 'desktop_light',
          testName: 'hub-02-pairing/pairing/paired'
        });
      }
    );
  });

  test('pairing/paired__narrow_light', async (t) => {
    await withWindow(
      t,
      { route: '/pairing', width: 360, height: 480, scenario: 'standalone', pairing: 'paired' },
      async (page) => {
        await expect(page.locator('main[data-phase="paired"]')).toBeVisible();
        await expect(page.getByRole('heading', { name: 'Paired with New phone' })).toBeVisible();
        await expect(page.getByRole('button', { name: 'Pair another', exact: true })).toBeVisible();
        await harness.assertSnapshot({
          page,
          bucket: 'hub-02-pairing',
          kind: 'screen',
          component: 'pairing',
          state: 'paired',
          variant: 'narrow_light',
          testName: 'hub-02-pairing/pairing/paired__narrow_light'
        });
      }
    );
  });

  test('pairing/error-before-start', async (t) => {
    await withWindow(
      t,
      { route: '/pairing', width: 420, height: 480, scenario: 'standalone-unset' },
      async (page) => {
        await expect(page.getByText("Standalone pairing couldn't start")).toBeVisible();
        // Unbound start failure: the backend sentence is the only remediation
        // copy, and the primary action opens the settings surface that can
        // bind a server instead of retrying an attempt that cannot succeed.
        await expect(page.getByRole('button', { name: 'Open Advanced settings' })).toBeVisible();
        await expect(page.getByRole('button', { name: 'Try again', exact: true })).toHaveCount(0);
        await expect(page.getByText(/Connect this Hub to a self-hosted server/)).toHaveCount(0);
        await harness.assertSnapshot({
          page,
          bucket: 'hub-02-pairing',
          kind: 'screen',
          component: 'pairing',
          state: 'error-before-start',
          variant: 'desktop_light',
          testName: 'hub-02-pairing/pairing/error-before-start'
        });
      }
    );
  });

  test('pairing/legacy-relay', async (t) => {
    await withWindow(
      t,
      { route: '/pairing', width: 420, height: 480, scenario: 'standalone-legacy' },
      async (page) => {
        await expect(page.getByText('Older relay configuration')).toBeVisible();
        await harness.assertSnapshot({
          page,
          bucket: 'hub-02-pairing',
          kind: 'screen',
          component: 'pairing',
          state: 'legacy-relay',
          variant: 'desktop_light',
          testName: 'hub-02-pairing/pairing/legacy-relay'
        });
      }
    );
  });
});

describe('hub-03-advanced', () => {
  const advancedScreens = [
    {
      state: 'loading',
      scenario: 'loading',
      wait: async (p) => expect(p.getByText('Loading Hub…')).toBeVisible()
    },
    {
      state: 'cloud',
      scenario: 'cloud',
      wait: async (p) => expect(p.getByText('WhaleRein Cloud')).toBeVisible()
    },
    {
      state: 'standalone-unset',
      scenario: 'standalone-unset',
      wait: async (p) => expect(p.getByText('No self-hosted server connected')).toBeVisible()
    },
    {
      state: 'standalone-legacy',
      scenario: 'standalone-legacy',
      wait: async (p) => expect(p.getByText('Older relay configuration')).toBeVisible()
    },
    {
      state: 'standalone-connected',
      scenario: 'standalone',
      wait: async (p) => expect(p.getByText('https://access.example.test')).toBeVisible()
    },
    {
      state: 'standalone-error',
      scenario: 'standalone-error',
      wait: async (p) => expect(p.getByText('Custom CA certificate imported')).toBeVisible()
    },
    {
      state: 'diagnostics-unavailable',
      scenario: 'no-diagnostics',
      wait: async (p) => expect(p.getByText('Endpoint unavailable')).toBeVisible()
    }
  ];

  for (const spec of advancedScreens) {
    test(`advanced/${spec.state}`, async (t) => {
      await withWindow(
        t,
        { route: '/advanced', width: 520, height: 580, scenario: spec.scenario },
        async (page) => {
          await spec.wait(page);
          await harness.assertSnapshot({
            page,
            bucket: 'hub-03-advanced',
            kind: 'screen',
            component: 'advanced',
            state: spec.state,
            variant: 'desktop_light',
            testName: `hub-03-advanced/advanced/${spec.state}`
          });
        }
      );
    });
  }

  test('advanced/rename-error', async (t) => {
    await withWindow(
      t,
      { route: '/advanced', width: 520, height: 580, scenario: 'standalone' },
      async (page) => {
        await expect(page.getByText('https://access.example.test')).toBeVisible();
        await page.evaluate(() => window.__whaleReinHubMock.setDisplayNameFailure(true));
        await page.getByLabel('Display name').fill('Workshop Mac');
        await page.getByRole('button', { name: 'Save name' }).click();
        await expect(page.locator('#rename-error')).toBeVisible();
        await harness.assertSnapshot({
          page,
          bucket: 'hub-03-advanced',
          kind: 'screen',
          component: 'advanced',
          state: 'rename-error',
          variant: 'desktop_light',
          testName: 'hub-03-advanced/advanced/rename-error'
        });
      }
    );
  });

  test('advanced/diagnostics-recent-errors', async (t) => {
    await withWindow(
      t,
      { route: '/advanced', width: 520, height: 580, scenario: 'errors' },
      async (page) => {
        const details = page.locator('details.diagnostic-errors');
        await expect(details).toBeVisible();
        await details.locator('summary').click();
        await harness.assertSnapshot({
          page,
          bucket: 'hub-03-advanced',
          kind: 'screen',
          component: 'advanced',
          state: 'diagnostics-recent-errors',
          variant: 'desktop_light',
          testName: 'hub-03-advanced/advanced/diagnostics-recent-errors'
        });
      }
    );
  });

  test('advanced/cloud__desktop_dark', async (t) => {
    await withWindow(
      t,
      { route: '/advanced', width: 520, height: 580, colorScheme: 'dark', scenario: 'cloud' },
      async (page) => {
        await expect(page.getByText('WhaleRein Cloud')).toBeVisible();
        await harness.assertSnapshot({
          page,
          bucket: 'hub-03-advanced',
          kind: 'screen',
          component: 'advanced',
          state: 'cloud',
          variant: 'desktop_dark',
          testName: 'hub-03-advanced/advanced/cloud__desktop_dark'
        });
      }
    );
  });

  test('advanced/standalone-connected__narrow_light', async (t) => {
    await withWindow(
      t,
      { route: '/advanced', width: 360, height: 580, scenario: 'standalone' },
      async (page) => {
        await expect(page.getByText('https://access.example.test')).toBeVisible();
        await harness.assertSnapshot({
          page,
          bucket: 'hub-03-advanced',
          kind: 'screen',
          component: 'advanced',
          state: 'standalone-connected',
          variant: 'narrow_light',
          testName: 'hub-03-advanced/advanced/standalone-connected__narrow_light'
        });
      }
    );
  });
});

describe('hub-04-enroll-modal', () => {
  test('enroll-modal/empty', async (t) => {
    await withWindow(
      t,
      { route: '/settings', width: 520, height: 580, scenario: 'signed-out' },
      async (page) => {
        await openEnrollModal(page);
        await harness.assertSnapshot({
          page,
          bucket: 'hub-04-enroll-modal',
          kind: 'sheet',
          component: 'enroll-modal',
          state: 'empty',
          variant: 'desktop_light',
          fullPage: false,
          testName: 'hub-04-enroll-modal/enroll-modal/empty'
        });
      }
    );
  });

  test('enroll-modal/empty__desktop_dark', async (t) => {
    await withWindow(
      t,
      { route: '/settings', width: 520, height: 580, colorScheme: 'dark', scenario: 'signed-out' },
      async (page) => {
        await openEnrollModal(page);
        await harness.assertSnapshot({
          page,
          bucket: 'hub-04-enroll-modal',
          kind: 'sheet',
          component: 'enroll-modal',
          state: 'empty',
          variant: 'desktop_dark',
          fullPage: false,
          testName: 'hub-04-enroll-modal/enroll-modal/empty__desktop_dark'
        });
      }
    );
  });

  test('enroll-modal/valid-code', async (t) => {
    await withWindow(
      t,
      { route: '/settings', width: 520, height: 580, scenario: 'signed-out' },
      async (page) => {
        const dialog = await openEnrollModal(page);
        await dialog.getByLabel('Host enrollment code').fill(HTTPS_ENROLL_CODE);
        await expect(dialog.getByText('Server recognized:')).toBeVisible();
        await harness.assertSnapshot({
          page,
          bucket: 'hub-04-enroll-modal',
          kind: 'sheet',
          component: 'enroll-modal',
          state: 'valid-code',
          variant: 'desktop_light',
          fullPage: false,
          testName: 'hub-04-enroll-modal/enroll-modal/valid-code'
        });
      }
    );
  });

  test('enroll-modal/invalid-code', async (t) => {
    await withWindow(
      t,
      { route: '/settings', width: 520, height: 580, scenario: 'signed-out' },
      async (page) => {
        const dialog = await openEnrollModal(page);
        await dialog.getByLabel('Host enrollment code').fill('not-a-valid-code');
        await expect(dialog.getByText(/not a valid enrollment code/i)).toBeVisible();
        await harness.assertSnapshot({
          page,
          bucket: 'hub-04-enroll-modal',
          kind: 'sheet',
          component: 'enroll-modal',
          state: 'invalid-code',
          variant: 'desktop_light',
          fullPage: false,
          testName: 'hub-04-enroll-modal/enroll-modal/invalid-code'
        });
      }
    );
  });

  test('enroll-modal/insecure-http', async (t) => {
    await withWindow(
      t,
      { route: '/settings', width: 520, height: 580, scenario: 'signed-out' },
      async (page) => {
        const dialog = await openEnrollModal(page);
        await dialog.getByLabel('Host enrollment code').fill(HTTP_ENROLL_CODE);
        await expect(dialog.getByText('Unencrypted HTTP connection')).toBeVisible();
        await assertEnrollDialogChrome(page, dialog, ['Connect anyway', 'Cancel']);
        const overflow = await dialog.evaluate((node) => ({
          dialog: node.scrollHeight - node.clientHeight,
          scrollers: [node, ...node.querySelectorAll('*')].filter((element) => {
            const style = getComputedStyle(element);
            return (
              (style.overflowY === 'auto' || style.overflowY === 'scroll') &&
              element.scrollHeight > element.clientHeight + 1
            );
          }).length
        }));
        assert.ok(overflow.dialog <= 1, `insecure-http dialog overflows by ${overflow.dialog}px`);
        assert.equal(overflow.scrollers, 0, 'insecure-http warning must fit without scrolling');
        await harness.assertSnapshot({
          page,
          bucket: 'hub-04-enroll-modal',
          kind: 'sheet',
          component: 'enroll-modal',
          state: 'insecure-http',
          variant: 'desktop_light',
          fullPage: false,
          testName: 'hub-04-enroll-modal/enroll-modal/insecure-http'
        });
      }
    );
  });

  test('enroll-modal/manual-entry', async (t) => {
    await withWindow(
      t,
      { route: '/settings', width: 520, height: 580, scenario: 'signed-out' },
      async (page) => {
        const dialog = await openEnrollModal(page);
        await dialog.getByRole('button', { name: 'Enter the URL and token manually' }).click();
        await expect(dialog.getByLabel('Server URL')).toBeVisible();
        // Switching to manual entry must not report the half-built URI as an
        // invalid single enrollment code before the owner types anything.
        await page.waitForTimeout(200);
        await expect(dialog.getByRole('alert')).toHaveCount(0);
        await harness.assertSnapshot({
          page,
          bucket: 'hub-04-enroll-modal',
          kind: 'sheet',
          component: 'enroll-modal',
          state: 'manual-entry',
          variant: 'desktop_light',
          fullPage: false,
          testName: 'hub-04-enroll-modal/enroll-modal/manual-entry'
        });
      }
    );
  });

  test('enroll-modal/failed-tls-untrusted', async (t) => {
    await withWindow(
      t,
      { route: '/settings', width: 520, height: 580, scenario: 'signed-out' },
      async (page) => {
        await page.evaluate(() => window.__whaleReinHubMock.setEnrollOutcome('tls_fail'));
        const dialog = await openEnrollModal(page);
        await dialog.getByLabel('Host enrollment code').fill(HTTPS_ENROLL_CODE);
        await expect(dialog.getByText('Server recognized:')).toBeVisible();
        await dialog.getByRole('button', { name: 'Connect and verify' }).click();
        await expect(dialog.getByText('Connection check')).toBeVisible();
        await expect(dialog.locator('.enroll-steps h3')).toBeFocused();
        await assertFailedEnrollStepVisible(page, dialog, 'transport');
        await harness.assertSnapshot({
          page,
          bucket: 'hub-04-enroll-modal',
          kind: 'sheet',
          component: 'enroll-modal',
          state: 'failed-tls-untrusted',
          variant: 'desktop_light',
          fullPage: false,
          testName: 'hub-04-enroll-modal/enroll-modal/failed-tls-untrusted'
        });
      }
    );
  });

  test('enroll-modal/failed-ws-upgrade', async (t) => {
    await withWindow(
      t,
      { route: '/settings', width: 520, height: 580, scenario: 'signed-out' },
      async (page) => {
        await page.evaluate(() => window.__whaleReinHubMock.setEnrollOutcome('ws_fail'));
        const dialog = await openEnrollModal(page);
        await dialog.getByLabel('Host enrollment code').fill(HTTPS_ENROLL_CODE);
        await expect(dialog.getByText('Server recognized:')).toBeVisible();
        await dialog.getByRole('button', { name: 'Connect and verify' }).click();
        await expect(dialog.getByText('Connection check')).toBeVisible();
        await expect(dialog.locator('.enroll-steps h3')).toBeFocused();
        await assertFailedEnrollStepVisible(page, dialog, 'ws');
        await harness.assertSnapshot({
          page,
          bucket: 'hub-04-enroll-modal',
          kind: 'sheet',
          component: 'enroll-modal',
          state: 'failed-ws-upgrade',
          variant: 'desktop_light',
          fullPage: false,
          testName: 'hub-04-enroll-modal/enroll-modal/failed-ws-upgrade'
        });
      }
    );
  });

  test('enroll-modal/ca-paste-error', async (t) => {
    await withWindow(
      t,
      { route: '/settings', width: 520, height: 580, scenario: 'signed-out' },
      async (page) => {
        const dialog = await openEnrollModal(page);
        await dialog.getByLabel('Host enrollment code').fill(HTTPS_ENROLL_CODE);
        await expect(dialog.getByText('Server recognized:')).toBeVisible();
        await dialog.getByRole('button', { name: /Custom CA certificate/i }).click();
        await dialog.getByRole('button', { name: 'Paste PEM text' }).click();
        await dialog.getByLabel('CA certificate PEM').fill('not-a-valid-pem');
        await dialog.getByRole('button', { name: 'Connect and verify' }).click();
        await expect(dialog.getByText(/must be PEM text/i)).toBeVisible();
        await expect(dialog.getByLabel('CA certificate PEM')).toBeFocused();
        const caError = dialog.getByText(
          'The CA certificate must be PEM text that contains a certificate.'
        );
        const { dialogBox, viewport } = await assertEnrollDialogChrome(page, dialog, [
          'Connect and verify',
          'Cancel'
        ]);
        assertBoxInside(await boxOf(caError), dialogBox, 'CA validation error inside dialog');
        assertBoxInside(await boxOf(caError), viewport, 'CA validation error in viewport');
        await harness.assertSnapshot({
          page,
          bucket: 'hub-04-enroll-modal',
          kind: 'sheet',
          component: 'enroll-modal',
          state: 'ca-paste-error',
          variant: 'desktop_light',
          fullPage: false,
          testName: 'hub-04-enroll-modal/enroll-modal/ca-paste-error'
        });
      }
    );
  });

  test('enroll-modal/request-error', async (t) => {
    await withWindow(
      t,
      { route: '/settings', width: 520, height: 580, scenario: 'signed-out' },
      async (page) => {
        await page.evaluate(() => window.__whaleReinHubMock.failNextEnroll());
        const dialog = await openEnrollModal(page);
        await dialog.getByLabel('Host enrollment code').fill(HTTPS_ENROLL_CODE);
        await expect(dialog.getByText('Server recognized:')).toBeVisible();
        await dialog.getByRole('button', { name: 'Connect and verify' }).click();
        await expect(dialog.getByText(/did not accept the enrollment request/i)).toBeVisible();
        await expect(dialog.locator('.enroll-error-notice')).toBeFocused();
        const { dialogBox, viewport } = await assertEnrollDialogChrome(page, dialog, [
          'Connect and verify',
          'Cancel'
        ]);
        const alert = dialog.getByRole('alert');
        assertBoxInside(await boxOf(alert), dialogBox, 'request error alert inside dialog');
        assertBoxInside(await boxOf(alert), viewport, 'request error alert in viewport');
        await harness.assertSnapshot({
          page,
          bucket: 'hub-04-enroll-modal',
          kind: 'sheet',
          component: 'enroll-modal',
          state: 'request-error',
          variant: 'desktop_light',
          fullPage: false,
          testName: 'hub-04-enroll-modal/enroll-modal/request-error'
        });
      }
    );
  });

  test('enroll-modal/succeeded', async (t) => {
    await withWindow(
      t,
      { route: '/settings', width: 520, height: 580, scenario: 'signed-out' },
      async (page) => {
        const dialog = await openEnrollModal(page);
        await dialog.getByLabel('Host enrollment code').fill(HTTPS_ENROLL_CODE);
        await expect(dialog.getByText('Server recognized:')).toBeVisible();
        await dialog.getByRole('button', { name: 'Connect and verify' }).click();
        await expect(dialog.getByText('Self-hosted server connected')).toBeVisible();
        await harness.assertSnapshot({
          page,
          bucket: 'hub-04-enroll-modal',
          kind: 'sheet',
          component: 'enroll-modal',
          state: 'succeeded',
          variant: 'desktop_light',
          fullPage: false,
          testName: 'hub-04-enroll-modal/enroll-modal/succeeded'
        });
      }
    );
  });
});

function pText(page, text) {
  return page.getByText(text);
}
