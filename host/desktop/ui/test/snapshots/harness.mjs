import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { appendFile, mkdir, readFile, rename, rm, writeFile } from 'node:fs/promises';
import { arch, platform as osPlatform, release } from 'node:os';
import { dirname, join, relative, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { PNG } from 'pngjs';
import { settleFonts, startHarness } from '../harness.mjs';

const packageRoot = fileURLToPath(new URL('../..', import.meta.url));
const defaultRepoRoot = fileURLToPath(new URL('../../../../../', import.meta.url));
const repoRoot = process.env.WHALEREIN_SNAPSHOT_REPO_ROOT
  ? resolve(process.env.WHALEREIN_SNAPSHOT_REPO_ROOT)
  : defaultRepoRoot;
const referenceRoot = process.env.WHALEREIN_SNAPSHOT_REFERENCE_ROOT
  ? resolve(process.env.WHALEREIN_SNAPSHOT_REFERENCE_ROOT)
  : join(packageRoot, 'test', '__Snapshots__');
const artifactRoot = process.env.WHALEREIN_SNAPSHOT_ARTIFACT_ROOT
  ? resolve(process.env.WHALEREIN_SNAPSHOT_ARTIFACT_ROOT)
  : join(repoRoot, '.local-docs', 'snapshots');

const FIXED_TIME = new Date('2026-01-01T00:00:00Z');
const MAX_DIFF_RATIO = 0.001; // 0.1% pixel budget (matches iOS precision 0.999)
const MAX_CHANNEL_NOISE = 2; // Absorb minor Chromium subpixel antialias jitter

const DETERMINISM_CSS = `
  *, *::before, *::after {
    animation-duration: 0s !important;
    animation-delay: 0s !important;
    animation-iteration-count: 1 !important;
    transition-duration: 0s !important;
    transition-delay: 0s !important;
    caret-color: transparent !important;
  }
`;

export function isRecordMode() {
  return process.env.WHALEREIN_SNAPSHOT_RECORD === '1' || process.env.RECORD_SNAPSHOTS === '1';
}

function gitCommit() {
  try {
    return execFileSync('git', ['rev-parse', '--short', 'HEAD'], {
      cwd: repoRoot,
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'ignore']
    }).trim();
  } catch {
    return 'unknown';
  }
}

function toPosixRelative(absPath) {
  return relative(repoRoot, absPath).split('\\').join('/');
}

async function atomicWriteJson(path, payload) {
  await mkdir(dirname(path), { recursive: true });
  const tmp = `${path}.${process.pid}.tmp`;
  await writeFile(tmp, `${JSON.stringify(payload, null, 2)}\n`, 'utf8');
  await rename(tmp, path);
}

function comparePngBuffers(expectedBuf, actualBuf) {
  const expected = PNG.sync.read(expectedBuf);
  const actual = PNG.sync.read(actualBuf);
  if (expected.width !== actual.width || expected.height !== actual.height) {
    return {
      matched: false,
      reason: `dimension mismatch: expected ${expected.width}x${expected.height}, got ${actual.width}x${actual.height}`,
      diffPng: null
    };
  }
  if (expected.data.equals(actual.data)) {
    return { matched: true, changedPixels: 0, diffPng: null };
  }
  const { width, height } = expected;
  const diff = new PNG({ width, height });
  let changedPixels = 0;
  let significantPixels = 0;

  for (let y = 0; y < height; y += 1) {
    for (let x = 0; x < width; x += 1) {
      const offset = (y * width + x) * 4;
      const dr = Math.abs(expected.data[offset] - actual.data[offset]);
      const dg = Math.abs(expected.data[offset + 1] - actual.data[offset + 1]);
      const db = Math.abs(expected.data[offset + 2] - actual.data[offset + 2]);
      const da = Math.abs(expected.data[offset + 3] - actual.data[offset + 3]);
      const maxDelta = Math.max(dr, dg, db, da);
      if (maxDelta === 0) {
        const gray = Math.round(
          (expected.data[offset] + expected.data[offset + 1] + expected.data[offset + 2]) / 9 + 160
        );
        diff.data.set([gray, gray, gray, 255], offset);
        continue;
      }
      changedPixels += 1;
      if (maxDelta > MAX_CHANNEL_NOISE) {
        significantPixels += 1;
        diff.data.set([255, 0, 85, 255], offset);
      } else {
        diff.data.set([255, 180, 200, 255], offset);
      }
    }
  }

  const totalPixels = width * height;
  const ratio = significantPixels / totalPixels;
  if (ratio <= MAX_DIFF_RATIO) {
    return { matched: true, changedPixels, significantPixels, diffPng: null };
  }
  return {
    matched: false,
    reason: `${significantPixels}/${totalPixels} pixels (${(ratio * 100).toFixed(3)}%) differed beyond noise threshold`,
    diffPng: PNG.sync.write(diff)
  };
}

export async function createSnapshotHarness() {
  const base = await startHarness();
  const mode = isRecordMode() ? 'record' : 'verify';
  const chromiumVersion = base.browser.version();
  const runManifestPath = join(artifactRoot, 'runs', 'hub.json');
  const resultsPath = join(artifactRoot, 'results', 'hub.jsonl');

  await atomicWriteJson(runManifestPath, {
    schemaVersion: 1,
    platform: 'hub',
    generatedAt: new Date().toISOString(),
    mode,
    runConfiguration: {
      chromium: `Chromium ${chromiumVersion}`,
      os: `${osPlatform()} ${release()}`,
      arch: arch(),
      gitCommit: gitCommit(),
      displayScale: 2.0,
      precision: 0.999,
      perceptualPrecision: 1.0
    }
  });
  await mkdir(dirname(resultsPath), { recursive: true });
  const hasNameFilter =
    process.execArgv.some((arg) => arg.startsWith('--test-name-pattern')) ||
    process.argv.some((arg) => arg.startsWith('--test-name-pattern'));
  if (!hasNameFilter) {
    await writeFile(resultsPath, '', 'utf8');
  }

  async function openWindow({
    route = '/settings',
    width = 520,
    height = 580,
    colorScheme = 'light',
    scenario,
    owner,
    pairing,
    debug = false,
    channel,
    beforeNavigate
  } = {}) {
    const context = await base.browser.newContext({
      viewport: { width, height },
      deviceScaleFactor: 2,
      colorScheme,
      locale: 'en-US',
      timezoneId: 'UTC',
      reducedMotion: 'reduce',
      permissions: ['clipboard-read', 'clipboard-write']
    });
    const page = await context.newPage();
    await page.clock.install({ time: FIXED_TIME });
    await page.addInitScript(() => {
      // Prevent background 2s polling timers from racing mid-screenshot.
      const originalSetInterval = window.setInterval.bind(window);
      window.setInterval = (fn, delay, ...rest) => {
        if (typeof delay === 'number' && delay >= 1000) return 0;
        return originalSetInterval(fn, delay, ...rest);
      };
    });
    if (beforeNavigate) await beforeNavigate(page);

    const params = new URLSearchParams();
    if (scenario) params.set('scenario', scenario);
    if (owner) params.set('owner', owner);
    if (pairing) params.set('pairing', pairing);
    if (debug) params.set('debug', '1');
    if (channel) params.set('channel', channel);
    const query = params.toString();
    await page.goto(`${base.baseURL}/${query ? `?${query}` : ''}#${route}`);
    await page.waitForFunction(() => Boolean(window.__whaleReinHubMock));
    await page.addStyleTag({ content: DETERMINISM_CSS });
    await settleFonts(page);
    return { context, page };
  }

  async function assertSnapshot({
    page,
    locator,
    bucket,
    kind,
    component,
    state,
    variant = 'desktop_light',
    fullPage = kind === 'screen',
    testName,
    blurFocus = true
  }) {
    if (blurFocus) {
      await page.evaluate(() => {
        if (document.activeElement instanceof HTMLElement) document.activeElement.blur();
      });
    }
    await settleFonts(page);
    await page.waitForTimeout(30);

    const fileName = `${state}__${variant}.png`;
    const refPath = join(referenceRoot, bucket, kind, component, fileName);
    const actualPath = join(artifactRoot, 'latest', 'hub', bucket, kind, component, fileName);
    const diffPath = join(
      artifactRoot,
      'latest',
      'hub',
      bucket,
      kind,
      component,
      `${state}__${variant}.diff.png`
    );

    const actualBuf = locator
      ? await locator.screenshot({ animations: 'disabled' })
      : await page.screenshot({ fullPage, animations: 'disabled' });

    await mkdir(dirname(actualPath), { recursive: true });
    await writeFile(actualPath, actualBuf);

    let existingRef = null;
    try {
      existingRef = await readFile(refPath);
    } catch (error) {
      if (error.code !== 'ENOENT') throw error;
    }

    let status;
    let diffRel = null;
    let failureMessage = null;

    if (isRecordMode()) {
      await mkdir(dirname(refPath), { recursive: true });
      await writeFile(refPath, actualBuf);
      await rm(diffPath, { force: true });
      status = existingRef ? 'matched' : 'new';
    } else if (!existingRef) {
      status = 'new';
      failureMessage =
        `Missing Hub snapshot reference for hub/${bucket}/${kind}/${component}/${state}__${variant}. ` +
        `Record with RECORD_SNAPSHOTS=1 ./repo test hub-snapshot`;
    } else {
      const comparison = comparePngBuffers(existingRef, actualBuf);
      if (comparison.matched) {
        await rm(diffPath, { force: true });
        status = 'matched';
      } else {
        status = 'changed';
        if (comparison.diffPng) {
          await mkdir(dirname(diffPath), { recursive: true });
          await writeFile(diffPath, comparison.diffPng);
          diffRel = toPosixRelative(diffPath);
        }
        failureMessage =
          `Hub snapshot mismatch for hub/${bucket}/${kind}/${component}/${state}__${variant}: ` +
          comparison.reason;
      }
    }

    const record = {
      id: `hub/${bucket}/${kind}/${component}/${state}__${variant}`,
      platform: 'hub',
      bucket,
      kind,
      component,
      state,
      variant,
      status,
      reference: toPosixRelative(refPath),
      actual: toPosixRelative(actualPath),
      diff: diffRel,
      test: testName,
      recordedAt: new Date().toISOString()
    };
    await appendFile(resultsPath, `${JSON.stringify(record)}\n`, 'utf8');

    if (failureMessage) {
      assert.fail(failureMessage);
    }
  }

  return {
    openWindow,
    assertSnapshot,
    close: () => base.close()
  };
}
