import { mkdir, writeFile } from 'node:fs/promises';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { chromium } from '@playwright/test';
import { build, preview } from 'vite';

const packageRoot = fileURLToPath(new URL('..', import.meta.url));
const repositoryRoot = fileURLToPath(new URL('../../../../', import.meta.url));
const defaultEvidenceRoot = join(
  repositoryRoot,
  '.local-docs',
  'acceptance',
  'add-whalerein-hub',
  'AC-04'
);
export const evidenceRoot = process.env.WR_HUB_EVIDENCE_DIR
  ? resolve(repositoryRoot, process.env.WR_HUB_EVIDENCE_DIR)
  : defaultEvidenceRoot;

export async function startHarness() {
  await build({
    root: packageRoot,
    configFile: join(packageRoot, 'vite.config.ts'),
    logLevel: 'warn'
  });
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
      'Chromium is unavailable. Run `pnpm exec playwright install chromium` and retry.',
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

export async function openPage(browser, options = {}) {
  const context = await browser.newContext({
    viewport: { width: 440, height: 820 },
    ...options
  });
  const page = await context.newPage();
  return { context, page };
}

export async function settleFonts(page) {
  await page.evaluate(() => document.fonts.ready.then(() => undefined));
}

export async function capture(page, name) {
  const path = join(evidenceRoot, name);
  await mkdir(dirname(path), { recursive: true });
  await page.screenshot({ path, fullPage: true, animations: 'disabled' });
  return path;
}

export async function writeEvidence(name, contents) {
  const path = join(evidenceRoot, name);
  await mkdir(dirname(path), { recursive: true });
  await writeFile(path, contents);
  return path;
}
