import { mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { chromium } from '@playwright/test';
import { build, preview } from 'vite';
import { browserCoverage } from './browser-coverage.mjs';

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
  const output = process.env.WHALEREIN_BROWSER_COVERAGE;
  const coverage = output ? browserCoverage(packageRoot, output) : undefined;
  const options = {
    root: packageRoot,
    configFile: join(packageRoot, 'vite.config.ts'),
    logLevel: 'warn',
    mode: 'hub-fixtures',
    build: {
      outDir,
      manifest: true,
      rolldownOptions: {
        input: [join(packageRoot, 'index.html'), join(packageRoot, 'src/lib/bridge.ts')],
        preserveEntrySignatures: 'strict'
      }
    },
    plugins: coverage ? [coverage.plugin] : []
  };
  let server;
  let address;
  let browser;
  let bridgeModule;
  try {
    await build(options);
    const manifest = JSON.parse(await readFile(join(outDir, '.vite/manifest.json'), 'utf8'));
    bridgeModule = manifest['src/lib/bridge.ts'].file;
    server = await preview({
      ...options,
      preview: { host: '127.0.0.1', port: 0, strictPort: false }
    });
    address = server.httpServer.address();
    if (!address || typeof address === 'string') {
      throw new Error('Vite preview did not expose a TCP address');
    }
    browser = await chromium.launch({
      executablePath: process.env.WHALEREIN_CHROMIUM_PATH || undefined,
      args: ['--force-color-profile=srgb']
    });
  } catch (error) {
    if (server) await server.close();
    await rm(outDir, { recursive: true, force: true });
    throw error;
  }
  return {
    baseURL: `http://127.0.0.1:${address.port}`,
    browser,
    bridgeModule,
    packageRoot,
    evidenceRoot,
    coverage,
    async close() {
      try {
        await coverage?.write();
      } finally {
        await browser.close();
        await server.close();
        await rm(outDir, { recursive: true, force: true });
      }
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
