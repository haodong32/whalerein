import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { mkdir, readFile, readdir, writeFile } from 'node:fs/promises';
import { join, relative, sep } from 'node:path';
import { fileURLToPath } from 'node:url';
import { after, before, test } from 'node:test';
import AxeBuilder from '@axe-core/playwright';
import { PNG } from 'pngjs';
import { comparePixels, readGolden } from './exact-pixels.mjs';
import { captureEvidence, openPage, settleFonts, startHarness, writeEvidence } from './harness.mjs';

const EXPECTED_EXPORTS = JSON.parse(
  await readFile(new URL('./fixtures/expected-exports.json', import.meta.url), 'utf8')
).exports;
const GALLERY_COMPONENTS = [
  'Card',
  'Badge',
  'Input',
  'Field',
  'Textarea',
  'Checkbox',
  'Switch',
  'RadioGroup',
  'Select',
  'Combobox',
  'DatePicker',
  'DateRangePicker',
  'TimeField',
  'Calendar',
  'RangeCalendar',
  'Slider',
  'Progress',
  'PinInput',
  'FileUpload',
  'Dialog',
  'AlertDialog',
  'DropdownMenu',
  'MenuItem',
  'Tooltip',
  'Popover',
  'Notice',
  'Toaster'
];

let harness;

before(async () => {
  harness = await startHarness();
});

after(async () => {
  await harness?.close();
});

async function eventually(check, message, timeout = 5000) {
  const started = Date.now();
  let last;
  while (Date.now() - started < timeout) {
    try {
      last = await check();
      if (last) return last;
    } catch (error) {
      last = error;
    }
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
  throw new Error(`${message}: ${last instanceof Error ? last.message : String(last)}`);
}

function firstAriaLine(locator) {
  return locator.ariaSnapshot().then((snapshot) => snapshot.split('\n')[0].trim());
}

async function unnamedDialogs(page) {
  const result = await new AxeBuilder({ page }).withRules(['aria-dialog-name']).analyze();
  return result.violations.map((violation) => violation.id);
}

function tokens(page) {
  return page.evaluate(() => {
    const style = getComputedStyle(document.documentElement);
    return {
      canvas: style.getPropertyValue('--wr-canvas').trim(),
      text: style.getPropertyValue('--wr-text').trim(),
      primary: style.getPropertyValue('--wr-primary').trim(),
      colorScheme: style.colorScheme,
      theme: document.documentElement.dataset.theme ?? 'system'
    };
  });
}

test('AC-01.exports package name and style entry resolve without private aliases', async () => {
  const { context, page } = await openPage(harness.browser, {
    viewport: { width: 1280, height: 900 }
  });
  try {
    await page.goto(`${harness.baseURL}/test/fixtures/imports.html`);
    await page.waitForFunction(() => Boolean(window.__wrUiProbe));
    const probe = await page.evaluate(() => window.__wrUiProbe);

    assert.deepEqual(probe.exports, [...EXPECTED_EXPORTS].sort());
    assert.equal(probe.exports.length, 30);
    assert.equal(probe.hasStyle, true, '@whalerein/ui/styles.css did not define --wr-canvas');
    assert.equal(probe.theme, 'system');

    const entry = await page.evaluate(() =>
      getComputedStyle(document.documentElement).getPropertyValue('--wr-canvas').trim()
    );
    assert.equal(entry, '#f5f5f5');

    await writeEvidence(
      'exports.json',
      JSON.stringify({ expected: EXPECTED_EXPORTS, observed: probe.exports }, null, 2) + '\n'
    );
  } finally {
    await context.close();
  }
});

test('AC-01.light-dark light, dark and system appearance expose distinct tokens', async () => {
  const { context, page } = await openPage(harness.browser, {
    viewport: { width: 1280, height: 900 }
  });
  try {
    await page.goto(`${harness.baseURL}/`);
    await settleFonts(page);
    const light = await tokens(page);
    assert.equal(light.theme, 'light');
    assert.equal(light.canvas, '#f5f5f5');
    assert.equal(light.text, '#242424');
    assert.equal(light.colorScheme, 'light');

    await page.getByRole('button', { name: 'Toggle appearance' }).click();
    await page.waitForFunction(() => document.documentElement.dataset.theme === 'dark');
    const dark = await tokens(page);
    assert.equal(dark.theme, 'dark');
    assert.equal(dark.canvas, '#202020');
    assert.equal(dark.text, '#eee');
    assert.equal(dark.colorScheme, 'dark');
    assert.notEqual(light.canvas, dark.canvas);
    assert.notEqual(light.text, dark.text);
    assert.notEqual(light.primary, dark.primary);

    await captureEvidence(page, 'gallery-dark.png');
    await page.getByRole('button', { name: 'Toggle appearance' }).click();
    await page.waitForFunction(() => document.documentElement.dataset.theme === 'light');
    await captureEvidence(page, 'gallery-light.png');

    const system = await openPage(harness.browser, {
      viewport: { width: 1280, height: 900 }
    });
    try {
      await system.page.emulateMedia({ colorScheme: 'dark' });
      await system.page.goto(`${harness.baseURL}/test/fixtures/imports.html`);
      await system.page.waitForFunction(() => Boolean(window.__wrUiProbe));
      const systemDark = await tokens(system.page);
      assert.equal(systemDark.theme, 'system');
      assert.equal(systemDark.colorScheme, 'dark');
      assert.equal(systemDark.canvas, '#202020');

      await system.page.emulateMedia({ colorScheme: 'light' });
      await system.page.reload();
      await system.page.waitForFunction(() => Boolean(window.__wrUiProbe));
      const systemLight = await tokens(system.page);
      assert.equal(systemLight.colorScheme, 'light');
      assert.equal(systemLight.canvas, '#f5f5f5');
    } finally {
      await system.context.close();
    }

    await writeEvidence('themes.json', JSON.stringify({ light, dark }, null, 2) + '\n');
  } finally {
    await context.close();
  }
});

test('AC-01.keyboard-focus Tab focus is visible, Escape closes Dialog and Select is keyboard operable', async () => {
  const { context, page } = await openPage(harness.browser, {
    viewport: { width: 1280, height: 900 }
  });
  try {
    await page.goto(`${harness.baseURL}/`);
    await settleFonts(page);

    await page.keyboard.press('Tab');
    const first = await page.evaluate(() => {
      const element = document.activeElement;
      if (!(element instanceof HTMLElement)) return null;
      return {
        label: element.getAttribute('aria-label'),
        text: element.textContent?.trim()
      };
    });
    assert.ok(first, 'Tab did not focus an element');
    assert.equal(first.label, 'Toggle appearance');

    const visited = [];
    for (let index = 0; index < 12; index += 1) {
      const focused = await page.evaluate(() => {
        const element = document.activeElement;
        if (!(element instanceof HTMLElement)) return null;
        const interactive =
          element.matches(
            'button, a[href], input, select, textarea, [role="combobox"], [role="checkbox"], [role="switch"], [role="slider"], [role="radio"], [role="option"], [tabindex]:not([tabindex="-1"])'
          ) && !element.matches('[disabled], [aria-disabled="true"]');
        let indicator = null;
        let node = element;
        for (let depth = 0; node && depth < 4; depth += 1, node = node.parentElement) {
          const style = getComputedStyle(node);
          const outline =
            style.outlineStyle !== 'none' && Number.parseFloat(style.outlineWidth) >= 2;
          const shadow = style.boxShadow && style.boxShadow !== 'none';
          if (outline || shadow) {
            indicator = {
              tag: node.tagName,
              outline: `${style.outlineStyle} ${style.outlineWidth}`,
              shadow: style.boxShadow
            };
            break;
          }
        }
        return {
          tag: element.tagName,
          role: element.getAttribute('role'),
          label:
            element.getAttribute('aria-label') ??
            element.getAttribute('placeholder') ??
            element.textContent?.trim().slice(0, 60) ??
            '',
          interactive,
          indicator
        };
      });
      assert.ok(focused, `Tab stop ${index + 1} did not focus an element`);
      assert.equal(focused.interactive, true, `Tab stop ${index + 1} is not interactive`);
      assert.ok(focused.indicator, `Tab stop ${index + 1} has no visible focus indicator`);
      visited.push(focused);
      await page.keyboard.press('Tab');
    }
    assert.ok(
      new Set(visited.map((entry) => `${entry.tag}:${entry.label}`)).size >= 8,
      'Tab did not visit a representative set of controls'
    );

    const trigger = page.getByRole('button', { name: 'Open dialog', exact: true });
    await trigger.click();
    const dialog = page.getByRole('dialog');
    await dialog.waitFor({ state: 'visible' });
    await page.keyboard.press('Escape');
    await dialog.waitFor({ state: 'hidden' });
    assert.equal(await trigger.evaluate((element) => element === document.activeElement), true);

    const select = page.getByRole('combobox', { name: 'Workspace', exact: true });
    await select.focus();
    await page.keyboard.press('ArrowDown');
    await page.keyboard.press('End');
    await page.keyboard.press('Enter');
    await eventually(
      async () => (await select.textContent())?.includes('Another workspace'),
      'Select did not accept keyboard selection'
    );

    await captureEvidence(page, 'keyboard-select.png');
    await writeEvidence(
      'keyboard-focus.json',
      JSON.stringify(
        {
          first,
          visited: visited.map(({ tag, role, label, indicator }) => ({
            tag,
            role,
            label,
            indicator
          })),
          dialog: 'Escape closed and restored focus',
          select: 'ArrowDown, End, Enter selected Another workspace'
        },
        null,
        2
      ) + '\n'
    );
  } finally {
    await context.close();
  }
});

test('AC-01.narrow-and-accessible 360 px layout has no overflow and no serious axe findings', async () => {
  const { context, page } = await openPage(harness.browser, {
    viewport: { width: 360, height: 900 }
  });
  try {
    await page.goto(`${harness.baseURL}/`);
    await settleFonts(page);
    const sizes = await page.evaluate(() => ({
      innerWidth: window.innerWidth,
      clientWidth: document.documentElement.clientWidth,
      documentWidth: document.documentElement.scrollWidth,
      bodyWidth: document.body.scrollWidth
    }));
    assert.ok(
      sizes.documentWidth <= sizes.clientWidth,
      `document overflows at 360 px: ${JSON.stringify(sizes)}`
    );
    assert.ok(
      sizes.bodyWidth <= sizes.clientWidth,
      `body overflows at 360 px: ${JSON.stringify(sizes)}`
    );

    const scan = async (theme) => {
      const result = await new AxeBuilder({ page })
        .withTags(['wcag2a', 'wcag2aa', 'wcag21aa', 'wcag22aa'])
        .analyze();
      const blocking = result.violations.filter(
        (violation) => violation.impact === 'serious' || violation.impact === 'critical'
      );
      assert.deepEqual(
        blocking.map((violation) => ({
          id: violation.id,
          impact: violation.impact,
          nodes: violation.nodes.length
        })),
        [],
        `${theme} axe scan reported serious or critical violations`
      );
      return {
        theme,
        viewport: sizes,
        violations: result.violations.map((violation) => ({
          id: violation.id,
          impact: violation.impact,
          help: violation.help,
          nodes: violation.nodes.length
        })),
        passes: result.passes.length
      };
    };

    const light = await scan('light');
    await captureEvidence(page, 'gallery-360-light.png');
    await page.getByRole('button', { name: 'Toggle appearance' }).click();
    await page.waitForFunction(() => document.documentElement.dataset.theme === 'dark');
    const dark = await scan('dark');
    await captureEvidence(page, 'gallery-360-dark.png');

    await writeEvidence('narrow-axe.json', JSON.stringify({ light, dark }, null, 2) + '\n');
  } finally {
    await context.close();
  }
});

test('AC-01.assets-licenses package tree is distributable, licensed and free of private references', async () => {
  const root = harness.packageRoot;
  const skip = new Set(['node_modules', 'dist', 'test-results', '.git']);
  const allowedRootFiles = new Set([
    '.gitignore',
    '.prettierignore',
    '.prettierrc.json',
    'README.md',
    'index.html',
    'package.json',
    'tsconfig.json',
    'vite.config.ts'
  ]);
  const allowedDirectories = new Set(['src', 'preview', 'licenses', 'test']);
  const allowedExtensions = new Set([
    '.css',
    '.html',
    '.json',
    '.md',
    '.mjs',
    '.png',
    '.svelte',
    '.ts',
    '.txt'
  ]);
  const forbiddenSegments = [
    '.env',
    '.pem',
    '.key',
    '.crt',
    '.csr',
    '.DS_Store',
    'secret',
    'credential',
    'id_rsa',
    '/certs/'
  ];
  const files = [];
  async function walk(directory) {
    for (const entry of await readdir(directory, { withFileTypes: true })) {
      if (skip.has(entry.name)) continue;
      const path = join(directory, entry.name);
      if (entry.isDirectory()) {
        await walk(path);
      } else if (entry.isFile()) {
        files.push(relative(root, path).split(sep).join('/'));
      } else {
        assert.fail(`unexpected non-regular package entry: ${path}`);
      }
    }
  }
  await walk(root);
  files.sort();

  for (const file of files) {
    const parts = file.split('/');
    if (parts.length === 1) {
      assert.ok(allowedRootFiles.has(file), `unexpected package root file: ${file}`);
    } else {
      assert.ok(allowedDirectories.has(parts[0]), `unexpected package directory: ${file}`);
    }
    const extension = file.includes('.') ? `.${file.split('.').pop()}` : '';
    if (!(parts.length === 1 && file.startsWith('.'))) {
      assert.ok(allowedExtensions.has(extension), `unexpected package file type: ${file}`);
    }
    for (const segment of forbiddenSegments) {
      assert.ok(
        !file.toLowerCase().includes(segment.toLowerCase()),
        `private or generated file in package tree: ${file}`
      );
    }
    if (extension === '.png') {
      assert.ok(
        file.startsWith('test/visual/goldens/button/'),
        `unreviewed binary asset in package tree: ${file}`
      );
    }
  }

  for (const required of [
    'README.md',
    'src/index.ts',
    'src/styles.css',
    'preview/main.ts',
    'licenses/noto-sans-sc.txt',
    'licenses/README.md',
    'test/visual/goldens/button/manifest.json'
  ]) {
    assert.ok(files.includes(required), `missing required package file: ${required}`);
  }

  const license = await readFile(join(root, 'licenses/noto-sans-sc.txt'), 'utf8');
  assert.match(license, /SIL OPEN FONT LICENSE Version 1\.1/);
  assert.equal(
    createHash('sha256').update(license).digest('hex'),
    '18aabf190848725e2576eefb5c29ba06aac1029d02132252a7f312eac2e50cf3',
    'Noto Sans SC licence text changed'
  );
  const readme = await readFile(join(root, 'README.md'), 'utf8');
  assert.ok(readme.includes('[Noto Sans SC license](licenses/noto-sans-sc.txt)'));
  assert.ok(!readme.includes('frontend/'));
  assert.ok(!readme.includes('e2e/'));

  const manifest = JSON.parse(
    await readFile(join(root, 'test/visual/goldens/button/manifest.json'), 'utf8')
  );
  for (const theme of ['light', 'dark']) {
    for (const specimen of ['board', 'stage']) {
      const asset = manifest[theme][specimen];
      const bytes = await readFile(join(root, 'test/visual/goldens/button', asset.file));
      assert.equal(
        createHash('sha256').update(bytes).digest('hex'),
        asset.sha256,
        `design baseline hash mismatch: ${asset.file}`
      );
    }
  }

  const forbiddenContent = [
    [new RegExp(['', 'Users', ''].join('/')), 'local absolute path'],
    [new RegExp(['whalerein', 'cloud'].join('-'), 'i'), 'private repository name'],
    [new RegExp(['frontend', 'packages'].join('/'), 'i'), 'private repository layout'],
    [new RegExp(['@whalerein', ['con', 'sole'].join('')].join('/'), 'i'), 'private package name'],
    [new RegExp(['log', 'to'].join(''), 'i'), 'private identity service reference'],
    [new RegExp(['apps', 'web'].join('/'), 'i'), 'private application path'],
    [new RegExp(['e2e', 'ui'].join('/'), 'i'), 'private test path'],
    [new RegExp('\\bClo' + 'ud\\b'), 'private product reference'],
    [new RegExp('\\bcon' + 'sole\\b', 'i'), 'private application reference'],
    [
      new RegExp([['local', 'Storage'].join(''), ['session', 'Storage'].join('')].join('|')),
      'browser persistence owned by consumers'
    ]
  ];
  for (const file of files.filter((entry) => !entry.startsWith('test/'))) {
    const extension = `.${file.split('.').pop()}`;
    if (!['.css', '.html', '.json', '.md', '.mjs', '.svelte', '.ts', '.txt'].includes(extension)) {
      continue;
    }
    const text = await readFile(join(root, file), 'utf8');
    for (const [pattern, reason] of forbiddenContent) {
      assert.ok(!pattern.test(text), `${reason} leaked into ${file}`);
    }
  }
  for (const file of files.filter(
    (entry) => entry.startsWith('src/') && entry.endsWith('.svelte')
  )) {
    const text = await readFile(join(root, file), 'utf8');
    assert.ok(!/\bfetch\s*\(|XMLHttpRequest|WebSocket\s*\(/.test(text), `network call in ${file}`);
  }

  const inventory = {
    files,
    bytes: files.length,
    licenseSha256: '18aabf190848725e2576eefb5c29ba06aac1029d02132252a7f312eac2e50cf3',
    forbiddenContentChecks: forbiddenContent.length,
    designBaselines: ['penpot-light.png', 'penpot-dark.png', 'stage-light.png', 'stage-dark.png']
  };
  await writeEvidence('package-inventory.json', JSON.stringify(inventory, null, 2) + '\n');
  await writeEvidence('package-tree.txt', files.join('\n') + '\n');
});

test('AC-01.gallery every reviewed component renders from the built gallery', async () => {
  const { context, page } = await openPage(harness.browser, {
    viewport: { width: 1280, height: 900 }
  });
  const errors = [];
  page.on('pageerror', (error) => errors.push(error.message));
  try {
    for (const component of GALLERY_COMPONENTS) {
      await page.goto(`${harness.baseURL}/?library-review=${component}&theme=light`);
      const scene = page.getByTestId('library-review');
      await scene.waitFor({ state: 'visible' });
      const visible = await scene.evaluate(
        (element) => element.querySelector(':scope > *') !== null
      );
      assert.equal(visible, true, `${component} rendered no gallery content`);
    }
    assert.deepEqual(errors, [], 'gallery raised page errors');
  } finally {
    await context.close();
  }
});

test('AC-01.progress indeterminate fill is animated while determinate fill is steady', async () => {
  const { context, page } = await openPage(harness.browser, {
    viewport: { width: 1280, height: 900 }
  });
  try {
    await visit(page, 'Progress');
    const indeterminate = page
      .getByRole('progressbar', { name: 'Checking status' })
      .locator('.wr-progress-fill');
    const moving = await indeterminate.evaluate((element) => {
      const style = getComputedStyle(element);
      return { name: style.animationName, duration: style.animationDuration };
    });
    assert.notEqual(
      moving.name,
      'none',
      'indeterminate progress must animate rather than freeze at 35%'
    );
    assert.ok(parseFloat(moving.duration) > 0, 'indeterminate progress needs a running duration');

    const determinate = page
      .getByRole('progressbar', { name: 'Progress 65%' })
      .locator('.wr-progress-fill');
    const steady = await determinate.evaluate((element) => getComputedStyle(element).animationName);
    assert.equal(steady, 'none', 'determinate progress must not sweep like unknown progress');
  } finally {
    await context.close();
  }
});

async function visit(page, component) {
  await page.goto(`${harness.baseURL}/?library-review=${component}&theme=light`);
  await page.getByTestId('library-review').waitFor({ state: 'visible' });
}

test('AC-01.overlays interactive components render their floating surface', async () => {
  const { context, page } = await openPage(harness.browser, {
    viewport: { width: 1280, height: 900 }
  });
  try {
    await visit(page, 'Popover');
    const popoverTrigger = page.getByRole('button', { name: 'Workspace details' });
    await popoverTrigger.click();
    await page.getByText('Hosts used: 1 of 3').waitFor();
    await page.keyboard.press('Escape');
    await page.getByText('Hosts used: 1 of 3').waitFor({ state: 'hidden' });
    await eventually(
      async () => popoverTrigger.evaluate((element) => element === document.activeElement),
      'Popover did not restore focus to its trigger'
    );

    await visit(page, 'DropdownMenu');
    const menuTrigger = page.getByRole('button', { name: 'Workspace actions' });
    await menuTrigger.click();
    await page.getByRole('menuitem', { name: 'Rename' }).waitFor();
    await page.getByRole('menuitem', { name: 'Rename' }).click();
    await page.getByRole('menu').waitFor({ state: 'hidden' });
    assert.equal(
      await menuTrigger.evaluate((element) => element === document.activeElement),
      true,
      'DropdownMenu did not restore focus to its trigger'
    );

    await visit(page, 'Tooltip');
    await page.getByRole('button', { name: 'About removal' }).hover();
    await page.getByText('Only confirmed enforcement revokes access.').waitFor();

    await visit(page, 'AlertDialog');
    await page.getByRole('button', { name: 'Open alert dialog' }).click();
    await page.getByRole('alertdialog').waitFor();
    await page.getByRole('button', { name: 'Cancel' }).click();
    await page.getByRole('alertdialog').waitFor({ state: 'hidden' });
    await page.getByRole('button', { name: 'Open alert dialog' }).click();
    await page.getByRole('button', { name: 'Remove Device' }).click();
    await page.getByRole('button', { name: 'Removing…' }).waitFor({ state: 'visible' });
    assert.equal(
      await page.getByRole('alertdialog').isVisible(),
      true,
      'AlertDialog closed while the removal was still busy'
    );

    await visit(page, 'Dialog');
    await page.getByRole('button', { name: 'Open dialog' }).click();
    await page.getByRole('dialog').waitFor();
    await page.getByRole('button', { name: 'Save changes' }).click();
    await page.getByRole('dialog').waitFor({ state: 'hidden' });
  } finally {
    await context.close();
  }
});

test('AC-01.inputs combobox, date pickers and file upload expose their states', async () => {
  const { context, page } = await openPage(harness.browser, {
    viewport: { width: 1280, height: 900 }
  });
  try {
    await visit(page, 'Combobox');
    await page.getByRole('combobox', { name: 'Find workspace' }).click();
    await page.keyboard.type('team');
    await page.getByRole('option', { name: 'Design team' }).click();
    await page.getByRole('button', { name: 'Find workspace' }).click();
    await page.keyboard.type('missing');
    await page.getByText('No matching workspace').waitFor();
    await page.keyboard.press('Escape');

    await visit(page, 'DatePicker');
    await page.getByRole('button', { name: 'Start date' }).click();
    await page.getByRole('button', { name: 'Next month' }).click();
    await page.getByRole('button', { name: 'Previous month' }).click();
    await page.locator('.wr-date-popover [role="button"][data-value="2026-05-15"]').click();

    await visit(page, 'DateRangePicker');
    await page.getByRole('button', { name: 'Date range' }).click();
    await page.getByRole('button', { name: 'Next month' }).click();
    await page.getByRole('button', { name: 'Previous month' }).click();
    await page.locator('.wr-date-popover [role="button"][data-value="2026-05-10"]').click();
    await page.locator('.wr-date-popover [role="button"][data-value="2026-05-14"]').click();

    await visit(page, 'FileUpload');
    const picker = page.locator('main .wr-upload input[type="file"]').first();
    assert.equal(
      await picker.getAttribute('accept'),
      '.pdf,.png,.jpg',
      'FileUpload did not forward the accept restriction its hint promises'
    );
    await picker.setInputFiles({
      name: 'workspace.pdf',
      mimeType: 'application/pdf',
      buffer: Buffer.from('fixture')
    });
    await page.getByText('workspace.pdf').waitFor();
    await page.getByRole('button', { name: 'Clear files' }).click();
  } finally {
    await context.close();
  }
});

test('AC-01.date-labels date components expose the supplied label as the calendar name', async () => {
  const { context, page } = await openPage(harness.browser, {
    viewport: { width: 1280, height: 900 }
  });
  try {
    await visit(page, 'Calendar');
    assert.equal(
      await page.getByRole('application').getAttribute('aria-label'),
      'Choose date May 2026',
      'Calendar ignored its label'
    );

    await visit(page, 'RangeCalendar');
    assert.equal(
      await page.getByRole('application').getAttribute('aria-label'),
      'Choose range May 2026',
      'RangeCalendar ignored its label'
    );

    await visit(page, 'DatePicker');
    await page.getByRole('button', { name: 'Start date', exact: true }).click();
    await page.locator('.wr-date-popover').waitFor({ state: 'visible' });
    assert.equal(
      await page.getByRole('application').getAttribute('aria-label'),
      'Start date May 2026',
      'DatePicker ignored its label'
    );
    await page.keyboard.press('Escape');
    await eventually(
      async () =>
        page
          .getByRole('button', { name: 'Start date', exact: true })
          .evaluate((element) => element === document.activeElement),
      'DatePicker did not restore focus to its trigger'
    );

    await visit(page, 'DateRangePicker');
    await page.getByRole('button', { name: 'Date range', exact: true }).click();
    await page.locator('.wr-date-popover').waitFor({ state: 'visible' });
    assert.equal(
      await page.getByRole('application').getAttribute('aria-label'),
      'Date range May 2026',
      'DateRangePicker ignored its label'
    );
    await page.keyboard.press('Escape');
    await eventually(
      async () =>
        page
          .getByRole('button', { name: 'Date range', exact: true })
          .evaluate((element) => element === document.activeElement),
      'DateRangePicker did not restore focus to its trigger'
    );
  } finally {
    await context.close();
  }
});

test('AC-01.combobox-value Combobox displays its value and restores the selected label when closed', async () => {
  const { context, page } = await openPage(harness.browser, {
    viewport: { width: 1280, height: 900 }
  });
  try {
    await visit(page, 'Combobox');
    const assigned = page.getByRole('combobox', { name: 'Assigned workspace' });
    assert.equal(
      await assigned.inputValue(),
      'Design team',
      'Combobox did not display the initial value label'
    );

    const find = page.getByRole('combobox', { name: 'Find workspace' });
    await find.click();
    await page.keyboard.type('missing');
    await page.getByText('No matching workspace').waitFor();
    await page.keyboard.press('Escape');
    await eventually(
      async () => (await find.inputValue()) === '',
      'Combobox kept unmatched filter text after closing'
    );

    await find.click();
    await page.keyboard.type('team');
    await page.getByRole('option', { name: 'Design team' }).waitFor();
    await page.keyboard.press('Enter');
    await eventually(
      async () => (await find.inputValue()) === 'Design team',
      'Combobox did not show the selected label'
    );

    await find.click();
    await page.keyboard.type('zzz');
    await page.keyboard.press('Escape');
    await eventually(
      async () => (await find.inputValue()) === 'Design team',
      'Combobox did not restore the selected label after closing'
    );
  } finally {
    await context.close();
  }
});

test('AC-01.controls-range-labels DateRangePicker exposes distinct start and end input labels', async () => {
  const { context, page } = await openPage(harness.browser, {
    viewport: { width: 1280, height: 900 }
  });
  try {
    await visit(page, 'DateRangePicker');
    const range = page.getByRole('group', { name: 'Date range', exact: true });
    await range.waitFor();
    const start = range.getByRole('group', { name: 'Start date', exact: true });
    const end = range.getByRole('group', { name: 'End date', exact: true });
    await start.waitFor();
    await end.waitFor();
    const parts = ['month', 'day', 'year'];
    for (const part of parts) {
      await start.getByRole('spinbutton', { name: `${part}, Start date`, exact: true }).waitFor();
      await end.getByRole('spinbutton', { name: `${part}, End date`, exact: true }).waitFor();
    }
    assert.equal(
      await start.getByRole('spinbutton').count(),
      parts.length,
      'Start date did not expose its three segments'
    );
    assert.equal(
      await end.getByRole('spinbutton').count(),
      parts.length,
      'End date did not expose its three segments'
    );
    assert.equal(
      await range.getByRole('spinbutton', { name: /Date range$/ }).count(),
      0,
      'DateRangePicker segments were labelled with only the group label'
    );
    assert.equal(
      await range.locator('[role="presentation"][aria-label]').count(),
      0,
      'DateRangePicker kept its start and end labels on presentation wrappers'
    );
  } finally {
    await context.close();
  }
});

test('AC-01.controls-notice-form Notice dismiss button does not submit a consumer form', async () => {
  const { context, page } = await openPage(harness.browser, {
    viewport: { width: 1280, height: 900 }
  });
  try {
    await visit(page, 'Form');
    const form = page.locator('form.form-review');
    const submissions = page.getByTestId('form-submissions');
    assert.equal(await submissions.textContent(), '0', 'The form fixture already submitted');

    const dismiss = form.getByRole('button', { name: 'Dismiss notice' });
    const dismissType = await dismiss.getAttribute('type');
    await dismiss.click();
    await page.waitForTimeout(100);
    assert.equal(
      await submissions.textContent(),
      '0',
      'Notice dismiss submitted its consumer form'
    );
    assert.equal(dismissType, 'button', 'Notice dismiss button is missing type="button"');
    await form.getByText('Notice dismissal requested.').waitFor();

    await form.getByRole('button', { name: 'Submit form' }).click();
    await eventually(
      async () => (await submissions.textContent()) === '1',
      'The form submit control did not submit'
    );
  } finally {
    await context.close();
  }
});

test('AC-01.controls-upload-form FileUpload remove button does not submit a consumer form', async () => {
  const { context, page } = await openPage(harness.browser, {
    viewport: { width: 1280, height: 900 }
  });
  try {
    await visit(page, 'Form');
    const form = page.locator('form.form-review');
    const submissions = page.getByTestId('form-submissions');
    assert.equal(await submissions.textContent(), '0', 'The form fixture already submitted');

    await form.locator('input[type="file"]').setInputFiles({
      name: 'workspace.pdf',
      mimeType: 'application/pdf',
      buffer: Buffer.from('fixture')
    });
    await form.getByText('workspace.pdf').waitFor();
    const clear = form.getByRole('button', { name: 'Clear files' });
    const clearType = await clear.getAttribute('type');
    // Programmatic activation keeps the form's default submission observable:
    // a pointer click clears the list and unmounts the button before the form's
    // default action runs, which would hide a missing type="button".
    await clear.evaluate((button) => button.click());
    await page.waitForTimeout(100);
    assert.equal(
      await submissions.textContent(),
      '0',
      'FileUpload remove submitted its consumer form'
    );
    assert.equal(clearType, 'button', 'FileUpload remove button is missing type="button"');
    await eventually(
      async () => (await form.getByText('workspace.pdf').count()) === 0,
      'FileUpload did not clear the selected file'
    );

    await form.getByRole('button', { name: 'Submit form' }).click();
    await eventually(
      async () => (await submissions.textContent()) === '1',
      'The form submit control did not submit'
    );
  } finally {
    await context.close();
  }
});

test('AC-01.controls-button-form Button defaults to type="button" and does not submit a consumer form', async () => {
  const { context, page } = await openPage(harness.browser, {
    viewport: { width: 1280, height: 900 }
  });
  try {
    await visit(page, 'Form');
    const form = page.locator('form.form-review');
    const submissions = page.getByTestId('form-submissions');
    const secondary = form.getByRole('button', { name: 'Secondary action' });
    assert.equal(await submissions.textContent(), '0', 'The form fixture already submitted');

    await secondary.click();
    await eventually(
      async () => (await page.getByTestId('secondary-clicks').textContent()) === '1',
      'Button click handler did not run'
    );
    await page.waitForTimeout(100);
    assert.equal(
      await submissions.textContent(),
      '0',
      'default Button submitted its consumer form'
    );
    assert.equal(await secondary.getAttribute('type'), 'button', 'Button is missing type="button"');
  } finally {
    await context.close();
  }
});

test('AC-01.controls-upload-focus FileUpload returns focus to its picker after clearing files', async () => {
  const { context, page } = await openPage(harness.browser, {
    viewport: { width: 1280, height: 900 }
  });
  try {
    await visit(page, 'Form');
    const form = page.locator('form.form-review');
    const picker = form.locator('input[type="file"]');
    await picker.setInputFiles({
      name: 'workspace.pdf',
      mimeType: 'application/pdf',
      buffer: Buffer.from('fixture')
    });
    await form.getByText('workspace.pdf').waitFor();

    const clear = form.getByRole('button', { name: 'Clear files' });
    await clear.focus();
    await page.keyboard.press('Enter');
    await eventually(
      async () => (await form.getByText('workspace.pdf').count()) === 0,
      'FileUpload did not clear the selected file'
    );
    await eventually(
      async () =>
        page.evaluate(
          () =>
            document.activeElement instanceof HTMLInputElement &&
            document.activeElement.type === 'file' &&
            document.activeElement.closest('.wr-upload') !== null
        ),
      'FileUpload lost focus after clearing files'
    );
  } finally {
    await context.close();
  }
});

test('AC-01.controls-pin-once PinInput announces the code once through its textbox', async () => {
  const { context, page } = await openPage(harness.browser, {
    viewport: { width: 1280, height: 900 }
  });
  try {
    await visit(page, 'PinInput');
    const cells = page.locator('[data-pin-input-cell]');
    const cellCount = await cells.count();
    assert.ok(cellCount >= 18, 'PinInput did not render its cells');
    assert.deepEqual(
      await cells.evaluateAll((nodes) => nodes.map((node) => node.getAttribute('aria-hidden'))),
      Array.from({ length: cellCount }, () => 'true'),
      'PinInput cells are exposed to assistive technology'
    );

    const partialRoot = page.locator('[data-pin-input-root]:has(input[aria-label="Partial code"])');
    const partialSnapshot = await partialRoot.ariaSnapshot();
    assert.match(partialSnapshot, /textbox "Partial code": "24"/);
    assert.doesNotMatch(
      partialSnapshot,
      /(^|\n)- text: 2 4(\n|$)/,
      'PinInput exposed its digits as static text as well as the input value'
    );
    assert.equal(
      await page.getByRole('textbox', { name: 'Partial code' }).inputValue(),
      '24',
      'PinInput lost the value of its textbox'
    );

    const disabledRoot = page.locator(
      '[data-pin-input-root]:has(input[aria-label="Unavailable code"])'
    );
    const disabledSnapshot = await disabledRoot.ariaSnapshot();
    assert.match(disabledSnapshot, /textbox "Unavailable code" \[disabled\]: "248130"/);
    assert.doesNotMatch(
      disabledSnapshot,
      /(^|\n)- text: 2 4 8 1 3 0(\n|$)/,
      'Disabled PinInput exposed its digits as static text'
    );
  } finally {
    await context.close();
  }
});

test('AC-01.controls-time-valuetext TimeField hour segments announce the rendered 12/24-hour value', async () => {
  const { context, page } = await openPage(harness.browser, {
    viewport: { width: 1280, height: 900 }
  });
  try {
    await visit(page, 'TimeField');
    const start = page.getByRole('group', { name: 'Start time' });
    const hour = start.locator('[data-segment="hour"]');
    assert.equal(await hour.getAttribute('aria-valuenow'), '9', '24-hour hour is not 9');
    assert.equal(
      await hour.getAttribute('aria-valuetext'),
      '9',
      '24-hour hour announced a day period'
    );
    const disabledHour = page
      .getByRole('group', { name: 'Disabled time' })
      .locator('[data-segment="hour"]');
    assert.equal(
      await disabledHour.getAttribute('aria-valuetext'),
      '17',
      'disabled 24-hour hour announced a day period'
    );

    const afternoonHour = page
      .getByRole('group', { name: 'Afternoon time' })
      .locator('[data-segment="hour"]');
    assert.equal(
      await afternoonHour.getAttribute('aria-valuenow'),
      '2',
      '12-hour hour reported its 24-hour value'
    );
    assert.equal(
      await afternoonHour.getAttribute('aria-valuetext'),
      '2 PM',
      '12-hour hour did not announce its day period'
    );

    await hour.focus();
    await page.keyboard.press('ArrowUp');
    await eventually(
      async () => (await hour.getAttribute('aria-valuetext')) === '10',
      'hour valuetext did not follow ArrowUp'
    );
  } finally {
    await context.close();
  }
});

test('AC-01.controls-field Field and Input associate labels, help and native states', async () => {
  const { context, page } = await openPage(harness.browser, {
    viewport: { width: 1280, height: 900 }
  });
  try {
    await visit(page, 'Field');
    const name = page.getByRole('textbox', { name: 'Workspace name', exact: true });
    assert.equal(await name.inputValue(), 'Personal workspace');
    assert.equal(await name.getAttribute('aria-describedby'), 'workspace-help');
    assert.equal(await name.getAttribute('aria-invalid'), 'false');
    assert.equal(await page.locator('label[for="workspace"]').textContent(), 'Workspace name');
    assert.equal(
      await page.locator('#workspace-help').textContent(),
      'Visible to workspace members.'
    );
    const email = page.getByRole('textbox', { name: 'Email address', exact: true });
    assert.equal(await email.getAttribute('aria-invalid'), 'true');
    assert.equal(await email.getAttribute('aria-describedby'), 'email-help');
    assert.equal(await page.locator('#email-help').textContent(), 'Enter a valid email address.');

    await visit(page, 'Input');
    assert.equal(await page.getByRole('textbox', { name: 'Disabled email' }).isDisabled(), true);
    assert.equal(
      await page.getByRole('textbox', { name: 'Read-only email' }).getAttribute('readonly'),
      ''
    );
    assert.equal(await page.getByRole('spinbutton', { name: 'Quantity' }).inputValue(), '100');
    assert.equal(await page.getByRole('searchbox', { name: 'Search' }).inputValue(), 'onboarding');
    assert.equal(
      await page.getByRole('textbox', { name: 'Password' }).getAttribute('type'),
      'password'
    );
    assert.equal(
      await page.getByRole('textbox', { name: 'Invalid email' }).getAttribute('aria-invalid'),
      'true'
    );
  } finally {
    await context.close();
  }
});

test('AC-01.controls-choice-semantics RadioGroup, Checkbox, Switch and Slider expose state and keyboard control', async () => {
  const { context, page } = await openPage(harness.browser, {
    viewport: { width: 1280, height: 900 }
  });
  try {
    await visit(page, 'RadioGroup');
    const group = page.getByRole('radiogroup', { name: 'Workspace' });
    const personal = group.getByRole('radio', { name: 'Personal workspace' });
    const team = group.getByRole('radio', { name: 'Design team' });
    const archived = group.getByRole('radio', { name: 'Archived workspace' });
    assert.equal(await personal.getAttribute('aria-checked'), 'true');
    assert.equal(await team.getAttribute('aria-checked'), 'false');
    assert.equal(await archived.isDisabled(), true, 'disabled radio option is not disabled');
    await group.getByText('Design team', { exact: true }).click();
    await eventually(
      async () => (await team.getAttribute('aria-checked')) === 'true',
      'RadioGroup label click did not select the option'
    );
    assert.equal(await personal.getAttribute('aria-checked'), 'false');
    assert.equal(await team.evaluate((element) => element === document.activeElement), true);
    await page.keyboard.press('ArrowUp');
    await eventually(
      async () => (await personal.getAttribute('aria-checked')) === 'true',
      'ArrowUp did not move RadioGroup selection'
    );
    assert.equal(await personal.evaluate((element) => element === document.activeElement), true);

    await visit(page, 'Checkbox');
    const unchecked = page.getByRole('checkbox', { name: 'Unchecked' });
    assert.equal(await unchecked.getAttribute('aria-checked'), 'false');
    await page.getByText('Unchecked', { exact: true }).click();
    await eventually(
      async () => (await unchecked.getAttribute('aria-checked')) === 'true',
      'Checkbox label click did not toggle exactly once'
    );
    await unchecked.focus();
    await page.keyboard.press('Space');
    await eventually(
      async () => (await unchecked.getAttribute('aria-checked')) === 'false',
      'Space did not toggle Checkbox'
    );
    assert.equal(
      await page.getByRole('checkbox', { name: 'Partially selected' }).getAttribute('aria-checked'),
      'mixed',
      'indeterminate Checkbox is not exposed as mixed'
    );
    assert.equal(
      await page.getByRole('checkbox', { name: 'Disabled' }).isDisabled(),
      true,
      'disabled Checkbox is not disabled'
    );

    await visit(page, 'Switch');
    const offSwitch = page.getByRole('switch', { name: 'Notifications off' });
    assert.equal(await offSwitch.getAttribute('aria-checked'), 'false');
    await page.getByText('Notifications off', { exact: true }).click();
    await eventually(
      async () => (await offSwitch.getAttribute('aria-checked')) === 'true',
      'Switch label click did not toggle the switch'
    );
    await offSwitch.focus();
    await page.keyboard.press('Space');
    await eventually(
      async () => (await offSwitch.getAttribute('aria-checked')) === 'false',
      'Space did not toggle Switch'
    );
    assert.equal(
      await page.getByRole('switch', { name: 'Unavailable' }).isDisabled(),
      true,
      'disabled Switch is not disabled'
    );

    await visit(page, 'Slider');
    const capacity = page.getByRole('slider', { name: 'Capacity 48%' });
    assert.equal(await capacity.getAttribute('aria-valuenow'), '48');
    assert.equal(await capacity.getAttribute('aria-valuemin'), '0');
    assert.equal(await capacity.getAttribute('aria-valuemax'), '100');
    await capacity.focus();
    await page.keyboard.press('ArrowRight');
    await eventually(
      async () => (await capacity.getAttribute('aria-valuenow')) === '49',
      'ArrowRight did not increment Slider'
    );
    await page.keyboard.press('End');
    await eventually(
      async () => (await capacity.getAttribute('aria-valuenow')) === '100',
      'End did not clamp Slider to its maximum'
    );
    const disabledSlider = page.getByRole('slider', { name: 'Unavailable capacity' });
    assert.equal(await disabledSlider.getAttribute('aria-valuenow'), '58');
    assert.equal(await disabledSlider.getAttribute('aria-disabled'), 'true');
    assert.equal(await disabledSlider.getAttribute('tabindex'), '-1');

    const threshold = page.getByRole('slider', { name: 'Threshold' });
    assert.equal(await threshold.getAttribute('aria-valuenow'), '50');
    await threshold.focus();
    await page.keyboard.press('ArrowRight');
    await eventually(
      async () => (await threshold.getAttribute('aria-valuenow')) === '60',
      'ArrowRight did not advance Slider by its step'
    );
    await page.keyboard.press('Home');
    await eventually(
      async () => (await threshold.getAttribute('aria-valuenow')) === '0',
      'Home did not clamp Slider to its minimum'
    );
    await page.keyboard.press('ArrowLeft');
    await page.waitForTimeout(100);
    assert.equal(
      await threshold.getAttribute('aria-valuenow'),
      '0',
      'Slider went below its minimum'
    );
    await page.keyboard.press('End');
    await eventually(
      async () => (await threshold.getAttribute('aria-valuenow')) === '100',
      'End did not clamp Slider to its maximum'
    );
    await page.keyboard.press('ArrowRight');
    await page.waitForTimeout(100);
    assert.equal(
      await threshold.getAttribute('aria-valuenow'),
      '100',
      'Slider exceeded its maximum'
    );
  } finally {
    await context.close();
  }
});

test('AC-01.alert-dialog-busy AlertDialog keeps focus inside and blocks cancellation while busy', async () => {
  const { context, page } = await openPage(harness.browser, {
    viewport: { width: 1280, height: 900 }
  });
  try {
    await visit(page, 'AlertDialog');
    await page.getByRole('button', { name: 'Open alert dialog' }).click();
    const dialog = page.getByRole('alertdialog');
    await dialog.waitFor({ state: 'visible' });
    const focusIsInsideDialog = () =>
      page.evaluate(() => {
        const active = document.activeElement;
        return active instanceof HTMLElement && active.closest('[role="alertdialog"]') !== null;
      });
    await eventually(focusIsInsideDialog, 'AlertDialog did not move focus inside on open');
    await eventually(
      async () =>
        (await page.evaluate(() => document.activeElement?.textContent?.trim())) === 'Cancel',
      'AlertDialog did not focus Cancel on open'
    );

    await page.getByRole('button', { name: 'Remove Device' }).click();
    await page.getByRole('button', { name: 'Removing…' }).waitFor({ state: 'visible' });
    await page.waitForTimeout(100);
    assert.equal(await focusIsInsideDialog(), true, 'AlertDialog lost focus while busy');
    assert.equal(
      await dialog.getAttribute('aria-busy'),
      'true',
      'busy AlertDialog did not expose aria-busy'
    );
    const cancel = page.getByRole('button', { name: 'Cancel' });
    assert.equal(
      await cancel.getAttribute('type'),
      'button',
      'AlertDialog Cancel is missing type="button"'
    );
    assert.equal(
      await cancel.getAttribute('aria-disabled'),
      'true',
      'busy AlertDialog did not expose Cancel as disabled'
    );

    await page.keyboard.press('Enter');
    await page.waitForTimeout(150);
    assert.equal(
      await dialog.isVisible(),
      true,
      'busy AlertDialog closed when Cancel was activated'
    );
    await page.keyboard.press('Space');
    await page.waitForTimeout(150);
    assert.equal(
      await dialog.isVisible(),
      true,
      'busy AlertDialog closed when Cancel was activated with Space'
    );
    await cancel.evaluate((element) => element.click());
    await page.waitForTimeout(150);
    assert.equal(await dialog.isVisible(), true, 'busy AlertDialog closed when Cancel was clicked');
    await page.keyboard.press('Escape');
    await page.waitForTimeout(150);
    assert.equal(await dialog.isVisible(), true, 'busy AlertDialog closed on Escape');
    await page.keyboard.press('Tab');
    assert.equal(await focusIsInsideDialog(), true, 'Tab moved focus out of the busy AlertDialog');
  } finally {
    await context.close();
  }
});

test('AC-01.dialog-busy Dialog blocks every dismissal path while busy and still closes programmatically', async () => {
  const { context, page } = await openPage(harness.browser, {
    viewport: { width: 1280, height: 900 }
  });
  try {
    await visit(page, 'Dialog');
    const trigger = page.getByRole('button', { name: 'Start busy save' });
    await trigger.click();
    const dialog = page.getByRole('dialog');
    await dialog.waitFor({ state: 'visible' });
    const close = page.getByRole('button', { name: 'Close dialog' });
    assert.equal(
      await close.getAttribute('type'),
      'button',
      'Dialog close control is missing type="button"'
    );

    await page.keyboard.press('Escape');
    await page.waitForTimeout(150);
    assert.equal(await dialog.isVisible(), true, 'busy Dialog closed on Escape');

    await page.mouse.click(4, 4);
    await page.waitForTimeout(200);
    assert.equal(await dialog.isVisible(), true, 'busy Dialog closed on overlay click');

    assert.equal(
      await close.getAttribute('aria-disabled'),
      'true',
      'busy Dialog did not expose the close control as disabled'
    );
    const closeBox = await close.boundingBox();
    assert.ok(closeBox, 'busy Dialog close control is not visible');
    await page.mouse.click(closeBox.x + closeBox.width / 2, closeBox.y + closeBox.height / 2);
    await page.waitForTimeout(150);
    assert.equal(
      await dialog.isVisible(),
      true,
      'busy Dialog closed when the close control was clicked'
    );

    await close.focus();
    await page.keyboard.press('Enter');
    await page.waitForTimeout(150);
    assert.equal(
      await dialog.isVisible(),
      true,
      'busy Dialog closed on Enter in the close control'
    );
    await page.keyboard.press('Space');
    await page.waitForTimeout(150);
    assert.equal(
      await dialog.isVisible(),
      true,
      'busy Dialog closed on Space in the close control'
    );

    const focusInsideDialog = () =>
      page.evaluate(
        () =>
          document.activeElement instanceof HTMLElement &&
          document.activeElement.closest('[role="dialog"]') !== null
      );
    assert.equal(await focusInsideDialog(), true, 'busy Dialog lost focus');
    await page.keyboard.press('Tab');
    assert.equal(await focusInsideDialog(), true, 'Tab moved focus out of the busy Dialog');
    assert.equal(
      await page.evaluate(() => document.activeElement?.textContent?.trim()),
      'Finish saving',
      'Tab was blocked on the busy close control instead of reaching the next action'
    );

    assert.equal(
      await dialog.getAttribute('aria-busy'),
      'true',
      'busy Dialog did not expose aria-busy'
    );

    // Completing the operation from the consumer can still close the dialog.
    await page.getByRole('button', { name: 'Finish saving' }).click();
    await dialog.waitFor({ state: 'hidden' });
    await eventually(
      async () =>
        (await page.evaluate(() => document.activeElement?.textContent?.trim())) ===
        'Start busy save',
      'busy Dialog did not restore focus to the control that opened it'
    );
    await eventually(
      async () =>
        (await page.evaluate(() => getComputedStyle(document.body).overflow)) !== 'hidden',
      'busy Dialog left the page scroll locked'
    );
  } finally {
    await context.close();
  }
});

test('AC-01.dialog-overflow-actions Dialog with actions near viewport height settles into scroll mode without oscillating', async () => {
  const { context, page } = await openPage(harness.browser, {
    viewport: { width: 1280, height: 500 }
  });
  const pageErrors = [];
  page.on('pageerror', (error) => {
    pageErrors.push(error.message);
  });
  try {
    await visit(page, 'Dialog');
    await page.getByRole('button', { name: 'Open dialog' }).click();
    const dialog = page.getByRole('dialog');
    await dialog.waitFor({ state: 'visible' });

    const result = await page.evaluate(async () => {
      const el = document.querySelector('[role="dialog"]');
      const head = el?.querySelector('.wr-dialog-head');
      const body = el?.querySelector('.wr-dialog-body');
      const actions = el?.querySelector('.wr-dialog-actions');
      if (!el || !head || !body || !actions) {
        throw new Error('Dialog structure missing head, body, or actions');
      }

      let toggles = 0;
      let lastScroll = el.classList.contains('wr-dialog--scroll');
      const observer = new MutationObserver(() => {
        const current = el.classList.contains('wr-dialog--scroll');
        if (current !== lastScroll) {
          toggles += 1;
          lastScroll = current;
        }
      });
      observer.observe(el, { attributes: true, attributeFilter: ['class'] });

      // Size the body so that head + body fits comfortably under `limit`,
      // while head + body + actions exceeds `limit`. This is the exact zone
      // where omitting actions height from the pinned-mode measurement causes
      // overflowing to oscillate between true and false.
      const limit = Number.parseFloat(getComputedStyle(el).maxHeight) || window.innerHeight - 32;
      const actionsHeight = actions.offsetHeight;
      const currentBodyHeight = body.scrollHeight;
      const spacer = document.createElement('div');
      spacer.dataset.testSpacer = 'true';
      const targetBodyHeight = Math.round(limit - head.offsetHeight - 66 - actionsHeight / 2);
      const spacerHeight = Math.max(10, targetBodyHeight - currentBodyHeight);
      spacer.style.height = `${spacerHeight}px`;
      body.appendChild(spacer);

      await new Promise((resolve) =>
        requestAnimationFrame(() => requestAnimationFrame(() => setTimeout(resolve, 150)))
      );

      const settledScroll = el.classList.contains('wr-dialog--scroll');
      const togglesWhenOverflowing = toggles;

      // Also verify shrinking back below the limit cleanly exits scroll mode.
      spacer.remove();
      await new Promise((resolve) =>
        requestAnimationFrame(() => requestAnimationFrame(() => setTimeout(resolve, 150)))
      );
      const settledFit = el.classList.contains('wr-dialog--scroll');
      const totalToggles = toggles;
      observer.disconnect();
      return {
        limit,
        actionsHeight,
        settledScroll,
        togglesWhenOverflowing,
        settledFit,
        totalToggles
      };
    });

    assert.deepEqual(
      pageErrors,
      [],
      `Dialog overflow check threw runtime errors: ${pageErrors.join('; ')}`
    );
    assert.equal(
      result.settledScroll,
      true,
      `Dialog with actions exceeding max-height did not settle into wr-dialog--scroll (${JSON.stringify(result)})`
    );
    assert.ok(
      result.togglesWhenOverflowing <= 2,
      `Dialog oscillated wr-dialog--scroll ${result.togglesWhenOverflowing} times (${JSON.stringify(result)})`
    );
    assert.equal(
      result.settledFit,
      false,
      `Dialog did not exit wr-dialog--scroll after content shrank (${JSON.stringify(result)})`
    );
  } finally {
    await context.close();
  }
});

test('AC-01.overlay-names floating surfaces expose their consumer label as the accessible name', async () => {
  const { context, page } = await openPage(harness.browser, {
    viewport: { width: 1280, height: 900 }
  });
  try {
    await visit(page, 'Popover');
    await page.getByRole('button', { name: 'Workspace details' }).click();
    await page.getByText('Hosts used: 1 of 3').waitFor();
    assert.match(
      await firstAriaLine(page.getByRole('dialog')),
      /^- dialog "Workspace details":?$/,
      'Popover dialog is unnamed'
    );
    assert.deepEqual(await unnamedDialogs(page), [], 'Popover dialog failed the name rule');
    await page.keyboard.press('Escape');

    await visit(page, 'DatePicker');
    await page.getByRole('button', { name: 'Start date', exact: true }).click();
    await page.locator('.wr-date-popover').waitFor({ state: 'visible' });
    assert.match(
      await firstAriaLine(page.getByRole('dialog')),
      /^- dialog "Start date":?$/,
      'DatePicker dialog is unnamed'
    );
    assert.deepEqual(await unnamedDialogs(page), [], 'DatePicker dialog failed the name rule');
    await page.keyboard.press('Escape');

    await visit(page, 'DateRangePicker');
    await page.getByRole('button', { name: 'Date range', exact: true }).click();
    await page.locator('.wr-date-popover').waitFor({ state: 'visible' });
    assert.match(
      await firstAriaLine(page.getByRole('dialog')),
      /^- dialog "Date range":?$/,
      'DateRangePicker dialog is unnamed'
    );
    assert.deepEqual(await unnamedDialogs(page), [], 'DateRangePicker dialog failed the name rule');
    await page.keyboard.press('Escape');

    await visit(page, 'DropdownMenu');
    await page.getByRole('button', { name: 'Workspace actions' }).click();
    await page.getByRole('menu').waitFor();
    assert.match(
      await firstAriaLine(page.getByRole('menu')),
      /^- menu "Workspace actions":?$/,
      'DropdownMenu menu is unnamed'
    );
    await page.keyboard.press('Escape');

    await visit(page, 'Select');
    await page.getByRole('combobox', { name: 'Workspace', exact: true }).click();
    await page.getByRole('listbox').waitFor();
    assert.match(
      await firstAriaLine(page.getByRole('listbox')),
      /^- listbox "Workspace":?$/,
      'Select listbox is unnamed'
    );
    await page.keyboard.press('Escape');

    await visit(page, 'Combobox');
    await page.getByRole('combobox', { name: 'Find workspace' }).click();
    await page.keyboard.type('a');
    await page.getByRole('listbox').waitFor();
    assert.match(
      await firstAriaLine(page.getByRole('listbox')),
      /^- listbox "Find workspace":?$/,
      'Combobox listbox is unnamed'
    );
    await page.keyboard.press('Escape');
  } finally {
    await context.close();
  }
});

test('AC-01.select-disabled-options disabled Select and Combobox options expose their disabled state', async () => {
  const { context, page } = await openPage(harness.browser, {
    viewport: { width: 1280, height: 900 }
  });
  try {
    await visit(page, 'Select');
    await page.getByRole('combobox', { name: 'Workspace', exact: true }).click();
    await page.getByRole('option', { name: 'Archived workspace' }).waitFor();
    assert.equal(
      await page.getByRole('option', { name: 'Archived workspace' }).getAttribute('aria-disabled'),
      'true',
      'disabled Select option did not expose aria-disabled'
    );
    assert.equal(
      await page.getByRole('option', { name: 'Personal workspace' }).getAttribute('aria-disabled'),
      null,
      'enabled Select option was marked disabled'
    );
    const selectContrast = await new AxeBuilder({ page }).withRules(['color-contrast']).analyze();
    assert.deepEqual(
      selectContrast.violations.map((violation) => violation.id),
      [],
      'disabled Select option text was evaluated as active text'
    );
    await page.keyboard.press('Escape');

    await visit(page, 'Combobox');
    await page.getByRole('combobox', { name: 'Find workspace' }).click();
    await page.keyboard.type('a');
    await page.getByRole('option', { name: 'Archived workspace' }).waitFor();
    assert.equal(
      await page.getByRole('option', { name: 'Archived workspace' }).getAttribute('aria-disabled'),
      'true',
      'disabled Combobox option did not expose aria-disabled'
    );
    assert.equal(
      await page.getByRole('option', { name: 'Design team' }).getAttribute('aria-disabled'),
      null,
      'enabled Combobox option was marked disabled'
    );
    const comboboxContrast = await new AxeBuilder({ page }).withRules(['color-contrast']).analyze();
    assert.deepEqual(
      comboboxContrast.violations.map((violation) => violation.id),
      [],
      'disabled Combobox option text was evaluated as active text'
    );
    await page.keyboard.press('Escape');
  } finally {
    await context.close();
  }
});

test('AC-01.controls-tooltip-role Tooltip exposes role="tooltip" and describes its trigger', async () => {
  const { context, page } = await openPage(harness.browser, {
    viewport: { width: 1280, height: 900 }
  });
  try {
    await visit(page, 'Tooltip');
    const trigger = page.getByRole('button', { name: 'About removal' });
    await trigger.hover();
    await page.getByText('Only confirmed enforcement revokes access.').waitFor();
    const tooltip = page.getByRole('tooltip');
    assert.equal(await tooltip.count(), 1, 'Tooltip content is not exposed with role="tooltip"');
    const tooltipId = await tooltip.getAttribute('id');
    assert.ok(tooltipId, 'Tooltip content is missing an id');
    assert.equal(
      await trigger.getAttribute('aria-describedby'),
      tooltipId,
      'Tooltip trigger is not described by the floating content'
    );

    await page.keyboard.press('Escape');
    await tooltip.waitFor({ state: 'hidden' });
    await eventually(
      async () => (await trigger.getAttribute('aria-describedby')) === null,
      'Tooltip trigger kept aria-describedby after closing'
    );

    await trigger.focus();
    await tooltip.waitFor({ state: 'visible' });
    assert.equal(
      await trigger.getAttribute('aria-describedby'),
      tooltipId,
      'keyboard focus did not associate the tooltip'
    );
    await trigger.blur();
    await tooltip.waitFor({ state: 'hidden' });
  } finally {
    await context.close();
  }
});

test('AC-01.toasts success, error and loading toasts render and dismiss', async () => {
  const { context, page } = await openPage(harness.browser, {
    viewport: { width: 1280, height: 900 }
  });
  try {
    await visit(page, 'Toaster');
    await page.getByRole('button', { name: 'Success toast' }).click();
    await page.getByText('Changes saved').waitFor();
    await page.getByRole('button', { name: 'View details' }).click();
    await page.waitForTimeout(400);

    await page.getByRole('button', { name: 'Error toast' }).click();
    await page.getByText('Changes could not be saved').waitFor();
    await page.waitForTimeout(300);
    await page.locator('[data-close-button]').first().click({ force: true });
    await page.waitForTimeout(400);

    await page.getByRole('button', { name: 'Loading toast' }).click();
    await page.getByText('Removing Device…').first().waitFor();
    assert.equal((await page.getByText('Removing Device…').count()) > 0, true);
    await page.waitForTimeout(300);
  } finally {
    await context.close();
  }
});

test('AC-01.toast-loading-persists pending loading toast stays visible until its operation settles', async () => {
  const { context, page } = await openPage(harness.browser, {
    viewport: { width: 1280, height: 900 }
  });
  try {
    await visit(page, 'Toaster');
    await page.getByRole('button', { name: 'Loading toast' }).click();
    await page.getByText('Removing Device…').first().waitFor();
    await page.waitForTimeout(4500);
    assert.equal(
      await page.getByText('Removing Device…').count(),
      1,
      'Loading toast auto-dismissed while its operation was still pending'
    );
  } finally {
    await context.close();
  }
});

const VISUAL_MANIFEST = JSON.parse(
  await readFile(new URL('./visual/goldens/button/manifest.json', import.meta.url), 'utf8')
);
const VISUAL_ROOT = fileURLToPath(new URL('./visual/goldens/button/', import.meta.url));
const VISUAL_THEMES = ['light', 'dark'];
const VISUAL_STATES = ['default', 'hover', 'pressed', 'focus', 'disabled', 'loading'];
const VISUAL_VARIANTS = [
  { variant: 'primary', label: 'Save changes', loading: 'Saving…' },
  { variant: 'secondary', label: 'View details', loading: 'Opening…' },
  { variant: 'ghost', label: 'Cancel', loading: 'Canceling…' },
  { variant: 'danger', label: 'Revoke access', loading: 'Revoking…' }
];
const VISUAL_SIZES = [
  { name: 'small', variant: 'primary', label: 'Small', width: 166, x: 48, y: 720, size: 'sm' },
  {
    name: 'default-size',
    variant: 'primary',
    label: 'Default',
    width: 166,
    x: 254,
    y: 720
  },
  {
    name: 'comfortable',
    variant: 'primary',
    label: 'Comfortable',
    width: 166,
    x: 460,
    y: 720,
    size: 'lg'
  },
  {
    name: 'leading-icon',
    variant: 'primary',
    label: 'Create session',
    width: 188,
    x: 720,
    y: 720,
    icon: 'leading'
  },
  {
    name: 'trailing-icon',
    variant: 'secondary',
    label: 'Open console',
    width: 188,
    x: 944,
    y: 720,
    icon: 'trailing'
  },
  {
    name: 'icon-only',
    variant: 'secondary',
    label: 'Create session',
    width: 40,
    x: 1170,
    y: 720,
    size: 'icon',
    icon: 'only'
  }
];
const visualMetrics = [];

function trace(message) {
  if (process.env.WR_UI_TRACE) process.stderr.write(`[visual] ${message}\n`);
}

function visualSourceLink(theme) {
  const { teamId, fileId, pageId } = VISUAL_MANIFEST;
  return `https://design.penpot.app/?screen=workspace&team-id=${teamId}&file-id=${fileId}&page-id=${pageId}&board-id=${VISUAL_MANIFEST[theme].board.id}`;
}

function crop(source, { x, y, width, height }) {
  const target = new PNG({ width, height });
  PNG.bitblt(source, target, x, y, width, height, 0, 0);
  return target;
}

async function compareSpecimen(page, theme, board, stagePath, specimen) {
  const {
    name,
    variant,
    label,
    loadingLabel,
    width,
    x,
    y,
    state = 'default',
    size = 'default',
    icon = ''
  } = specimen;
  const matrix = y < 600;
  const rect = { x: x - 12, y: y - 10, width: width + 24, height: matrix ? 56 : 60 };
  const params = new URLSearchParams({
    'button-pilot': '',
    theme,
    label,
    variant,
    state,
    size,
    icon,
    canvas: VISUAL_MANIFEST[theme].canvas,
    width: String(width),
    sceneHeight: String(rect.height)
  });
  if (loadingLabel !== undefined) params.set('loadingLabel', loadingLabel);
  if (matrix) {
    params.set('stageX', String(32 - rect.x));
    params.set('stageY', String(270 - rect.y));
  }
  trace(`start ${theme}/${name}`);
  if (matrix) {
    await page.route('**/__button-pilot-stage.png', (route) => {
      trace(`route ${theme}/${name}`);
      return route.fulfill({ path: stagePath, contentType: 'image/png' });
    });
  } else {
    await page.unroute('**/__button-pilot-stage.png');
  }
  await page.goto(`${harness.baseURL}/?${params}`);
  trace(`goto ${theme}/${name}`);
  const scene = page.getByTestId('button-pilot');
  const button = page.getByRole('button', { name: loadingLabel ?? label, exact: true });
  await button.waitFor({ state: 'visible' });
  await settleFonts(page);
  trace(`fonts ${theme}/${name}`);
  if (matrix) {
    await page.evaluate(() => {
      const stage = new Image();
      stage.src = '/__button-pilot-stage.png';
      return stage.decode();
    });
  }
  if (state === 'hover' || state === 'pressed') await button.hover();
  if (state === 'pressed') await page.mouse.down();
  if (state === 'focus') {
    await page.keyboard.press('Tab');
    assert.equal(
      await button.evaluate((element) => element === document.activeElement),
      true,
      `${name} did not receive keyboard focus`
    );
  }
  let actualBytes;
  try {
    if (state === 'disabled' || state === 'loading') {
      assert.equal(await button.isDisabled(), true, `${name} is not disabled`);
    }
    if (state === 'loading') {
      assert.equal(await button.getAttribute('aria-busy'), 'true');
    }
    trace(`shot ${theme}/${name}`);
    actualBytes = await scene.screenshot({ animations: 'disabled', scale: 'css' });
    trace(`shot-done ${theme}/${name}`);
  } finally {
    if (state === 'pressed') await page.mouse.up();
  }

  const actual = PNG.sync.read(actualBytes);
  const expected = crop(board, rect);
  const margin = { x: 0, y: 0, width: 3, height: rect.height };
  const backdrop = comparePixels(crop(expected, margin), crop(actual, margin));
  const result = comparePixels(expected, actual);
  const total = rect.width * rect.height;
  const metrics = {
    case: name,
    theme,
    state,
    ...rect,
    totalPixels: total,
    changedPixels: result.changedPixels,
    bounds: result.bounds,
    backdropChangedPixels: backdrop.changedPixels,
    significantPixels: result.significantPixels,
    significantRatio: result.significantPixels / total,
    meanDelta: result.meanDelta,
    maxDelta: result.maxDelta,
    browser: page.context().browser()?.version(),
    source: visualSourceLink(theme)
  };
  visualMetrics.push(metrics);

  const significantRatio = result.significantPixels / total;
  if (result.diff || backdrop.changedPixels > 0) {
    const directory = join(harness.packageRoot, 'test-results', 'visual', theme);
    await mkdir(directory, { recursive: true });
    await writeFile(join(directory, `${name}-actual.png`), actualBytes);
    if (result.diff)
      await writeFile(join(directory, `${name}-diff.png`), PNG.sync.write(result.diff));
    await writeFile(join(directory, `${name}-expected.png`), PNG.sync.write(expected));
    await writeFile(join(directory, `${name}-metrics.json`), JSON.stringify(metrics, null, 2));
  }
  assert.equal(
    backdrop.changedPixels,
    0,
    `${theme}/${name} backdrop differs by ${backdrop.changedPixels} pixels`
  );
  // Penpot board exports and browser rasterisation differ at glyph edges even
  // when layout, colour and geometry agree. Keep the backdrop exact and bound
  // the remaining anti-aliasing variance; record exact metrics for review.
  assert.ok(
    significantRatio <= 0.06,
    `${theme}/${name} has ${result.significantPixels}/${total} significant pixel changes (${(significantRatio * 100).toFixed(2)}%); source ${visualSourceLink(theme)}; artifacts test-results/visual/${theme}`
  );
  assert.ok(
    result.meanDelta <= 3,
    `${theme}/${name} mean channel delta ${result.meanDelta.toFixed(2)} exceeds 3; artifacts test-results/visual/${theme}`
  );
}

async function compareTheme(theme) {
  const inputs = VISUAL_MANIFEST[theme];
  const stagePath = join(VISUAL_ROOT, inputs.stage.file);
  const board = await readGolden(join(VISUAL_ROOT, inputs.board.file), inputs.board.sha256);
  await readGolden(stagePath, inputs.stage.sha256);
  const { context, page } = await openPage(harness.browser, {
    viewport: { width: 1280, height: 900 },
    deviceScaleFactor: 1,
    locale: 'en-US',
    timezoneId: 'UTC'
  });
  page.setDefaultTimeout(20000);
  page.setDefaultNavigationTimeout(20000);
  try {
    for (const [row, { variant, label, loading }] of VISUAL_VARIANTS.entries()) {
      for (const [column, state] of VISUAL_STATES.entries()) {
        await compareSpecimen(page, theme, board, stagePath, {
          name: `${variant}-${state}`,
          variant,
          state,
          label,
          loadingLabel: state === 'loading' ? loading : undefined,
          x: 208 + 198 * column,
          y: 284 + 78 * row,
          width: 154
        });
      }
    }
    for (const specimen of VISUAL_SIZES) {
      await compareSpecimen(page, theme, board, stagePath, specimen);
    }
  } finally {
    await context.close();
  }
}

const visualTest = process.env.WR_UI_VISUAL ? test : test.skip;
for (const theme of VISUAL_THEMES) {
  visualTest(
    `AC-01.visual-baselines ${theme} button specimens match committed Penpot design baselines`,
    async () => {
      await compareTheme(theme);
      assert.equal(
        visualMetrics.filter((entry) => entry.theme === theme).length,
        30,
        `${theme} did not compare every specimen`
      );
      await writeEvidence('visual-metrics.json', JSON.stringify(visualMetrics, null, 2) + '\n');
    }
  );
}
