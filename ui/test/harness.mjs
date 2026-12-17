import { mkdir, writeFile } from 'node:fs/promises';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { chromium } from '@playwright/test';
import { build, preview } from 'vite';
import { browserCoverage } from './browser-coverage.mjs';

const packageRoot = fileURLToPath(new URL('..', import.meta.url));
const repositoryRoot = fileURLToPath(new URL('../../', import.meta.url));
const evidenceRoot = process.env.WR_UI_EVIDENCE_DIR
  ? resolve(repositoryRoot, process.env.WR_UI_EVIDENCE_DIR)
  : null;

let activeCoverage;

export async function startHarness() {
  const coverageOutput = process.env.WHALEREIN_BROWSER_COVERAGE;
  const coverage = coverageOutput ? browserCoverage(packageRoot, coverageOutput) : undefined;
  activeCoverage = coverage;
  const config = {
    root: packageRoot,
    configFile: join(packageRoot, 'vite.config.ts'),
    logLevel: 'warn',
    ...(coverage ? { plugins: [coverage.plugin] } : {})
  };
  if (!process.env.WR_UI_SKIP_BUILD) {
    await build(config);
  }
  const server = await preview({
    ...config,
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
    coverage,
    async close() {
      try {
        await coverage?.write();
      } finally {
        activeCoverage = undefined;
        await browser.close();
        await server.httpServer.close();
      }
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
  // A navigation starts a fresh JavaScript realm and drops its counters, so
  // collect the current document before navigating, reloading or closing. This
  // lets every page a test visits contribute without changing the test bodies.
  const collect = async () => {
    if (activeCoverage && !page.isClosed()) {
      await activeCoverage.collect(page);
    }
  };
  const goto = page.goto.bind(page);
  page.goto = async (...args) => {
    await collect();
    return goto(...args);
  };
  const reload = page.reload.bind(page);
  page.reload = async (...args) => {
    await collect();
    return reload(...args);
  };
  const close = context.close.bind(context);
  context.close = async (...args) => {
    try {
      await collect();
    } finally {
      await close(...args);
    }
  };
  return { context, page };
}

export async function settleFonts(page) {
  await page.evaluate(() => document.fonts.ready.then(() => undefined));
}
