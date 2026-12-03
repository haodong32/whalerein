import { mkdir, writeFile } from 'node:fs/promises';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { chromium } from '@playwright/test';
import { build, preview } from 'vite';

const packageRoot = fileURLToPath(new URL('..', import.meta.url));
const repositoryRoot = fileURLToPath(new URL('../../../', import.meta.url));
const evidenceRoot = process.env.WR_UI_EVIDENCE_DIR
  ? resolve(repositoryRoot, process.env.WR_UI_EVIDENCE_DIR)
  : null;

export async function startHarness() {
  if (!process.env.WR_UI_SKIP_BUILD) {
    await build({
      root: packageRoot,
      configFile: join(packageRoot, 'vite.config.ts'),
      logLevel: 'warn'
    });
  }
  const server = await preview({
    root: packageRoot,
    configFile: join(packageRoot, 'vite.config.ts'),
    logLevel: 'warn',
    preview: { host: '127.0.0.1', port: 0, strictPort: false }
  });
  const address = server.httpServer.address();
  if (address === null || typeof address === 'string') {
    throw new Error('Vite preview did not expose a TCP address');
  }
  let browser;
  try {
    browser = await chromium.launch({ args: ['--force-color-profile=srgb'] });
  } catch (error) {
    await server.httpServer.close();
    throw new Error(
      'Chromium is unavailable. Run `pnpm --filter @whalerein/ui exec playwright install chromium` and retry.',
      { cause: error }
    );
  }
  return {
    baseURL: `http://127.0.0.1:${address.port}`,
    browser,
    packageRoot,
    evidenceRoot,
    async close() {
      await browser.close();
      await server.httpServer.close();
    }
  };
}

export async function writeEvidence(name, contents) {
  if (!evidenceRoot) return;
  const path = join(evidenceRoot, name);
  await mkdir(dirname(path), { recursive: true });
  await writeFile(path, contents);
}

export async function captureEvidence(page, name) {
  if (!evidenceRoot) return;
  const path = join(evidenceRoot, name);
  await mkdir(dirname(path), { recursive: true });
  await page.screenshot({ path, fullPage: true, animations: 'disabled' });
}

export async function openPage(browser, options = {}) {
  const context = await browser.newContext(options);
  const page = await context.newPage();
  return { context, page };
}

export async function settleFonts(page) {
  await page.evaluate(() => document.fonts.ready.then(() => undefined));
}
