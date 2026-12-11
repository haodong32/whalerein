import { writeFile } from 'node:fs/promises';
import { isAbsolute, relative, resolve, sep } from 'node:path';
import istanbulCoverage from 'istanbul-lib-coverage';
import instrument from 'istanbul-lib-instrument';
import sourceMaps from 'istanbul-lib-source-maps';

export function browserCoverage(packageRoot, output) {
  const sourceRoot = resolve(packageRoot, 'src');
  const coverage = istanbulCoverage.createCoverageMap({});
  let observed = false;

  function isAppSource(file) {
    const name = relative(sourceRoot, file);
    return (
      name !== '' &&
      !name.startsWith('..') &&
      !isAbsolute(name) &&
      /\.(svelte|ts)$/.test(name) &&
      !name.startsWith(`lib${sep}bridge.mock`)
    );
  }

  return {
    plugin: {
      name: 'hub-browser-coverage',
      enforce: 'post',
      transform(code, id) {
        if (!isAppSource(id)) return;
        const instrumenter = instrument.createInstrumenter({ produceSourceMap: true });
        const instrumented = instrumenter.instrumentSync(code, id, this.getCombinedSourcemap());
        // Seed zero counts before running the browser, including lazily loaded modules.
        coverage.addFileCoverage(instrumenter.lastFileCoverage());
        return { code: instrumented, map: instrumenter.lastSourceMap() };
      }
    },
    async collect(page) {
      const counters = await page.evaluate(() => globalThis.__coverage__ ?? {});
      observed ||= Object.keys(counters).length > 0;
      coverage.merge(counters);
    },
    async write() {
      if (!observed) throw new Error('Chromium did not return any Hub source counters');
      const mapped = await sourceMaps.createSourceMapStore().transformCoverage(coverage);
      let totalLineCount = 0;
      let coveredLineCount = 0;
      for (const file of mapped.files().filter(isAppSource)) {
        const lines = mapped.fileCoverageFor(file).toSummary().lines;
        totalLineCount += lines.total;
        coveredLineCount += lines.covered;
      }
      await writeFile(output, JSON.stringify({ totalLineCount, coveredLineCount }));
    }
  };
}
