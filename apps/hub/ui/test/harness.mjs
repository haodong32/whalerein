import { mkdir, mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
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
  const outDir = await mkdtemp(join(tmpdir(), 'whalerein-hub-fixtures-'));
  const options = {
    root: packageRoot,
    configFile: join(packageRoot, 'vite.config.ts'),
    logLevel: 'warn',
    mode: 'hub-fixtures',
    build: { outDir }
  };
  let server;
  let address;
  let browser;
  try {
    await build(options);
    server = await preview({
      ...options,
      preview: { host: '127.0.0.1', port: 0, strictPort: false }
    });
    address = server.httpServer.address();
    if (!address || typeof address === 'string') {
      throw new Error('Vite preview did not expose a TCP address');
    }
    browser = await chromium.launch({ args: ['--force-color-profile=srgb'] });
  } catch (error) {
    if (server) await server.close();
    await rm(outDir, { recursive: true, force: true });
    throw error;
  }
  return {
    baseURL: `http://127.0.0.1:${address.port}`,
    browser,
    packageRoot,
    evidenceRoot,
    async close() {
      await browser.close();
      await server.close();
      await rm(outDir, { recursive: true, force: true });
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
