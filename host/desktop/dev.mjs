#!/usr/bin/env node
// Local Hub development launcher.
//
// The tray application embeds its Svelte bundle, so a UI change needs a rebuild
// before the app sees it. This script builds that bundle, starts the app in an
// isolated state directory and pins the loopback diagnostics listener. See
// host/desktop/README.md for the workflow.

import { spawn, spawnSync } from 'node:child_process';
import { existsSync, mkdirSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const repoRoot = resolve(dirname(fileURLToPath(import.meta.url)), '..', '..');
const windows = process.platform === 'win32';
const pnpm = windows ? 'pnpm.cmd' : 'pnpm';

function usage() {
  console.log(`usage: pnpm hub [app|ui] [-- <app arguments>]

  app (default)  build host/desktop/ui, then run the tray application
  ui             run the Vite dev server for the browser-only mock bridge

app arguments are forwarded to the binary, for example --autostart.`);
}

function fail(message) {
  console.error(`hub dev: ${message}`);
  process.exit(1);
}

function run(command, args) {
  const result = spawnSync(command, args, {
    cwd: repoRoot,
    stdio: 'inherit',
    shell: windows
  });
  if (result.error) fail(`${command} could not start: ${result.error.message}`);
  if (result.status !== 0) process.exit(result.status ?? 1);
}

const argv = process.argv.slice(2);
if (argv.includes('--help') || argv.includes('-h')) {
  usage();
  process.exit(0);
}

let mode = 'app';
let appArgs = argv;
if (argv[0] === 'app' || argv[0] === 'ui') {
  mode = argv[0];
  appArgs = argv.slice(1);
} else if (argv[0] && !argv[0].startsWith('-')) {
  fail(`unknown mode "${argv[0]}"; use app or ui`);
}
// pnpm forwards its own separator, so `pnpm hub -- --autostart` arrives as
// `-- --autostart`; cargo adds exactly one separator for the app arguments.
if (appArgs[0] === '--') appArgs = appArgs.slice(1);

if (!existsSync(join(repoRoot, 'node_modules', '.modules.yaml'))) {
  console.log('hub dev: installing workspace dependencies');
  run(pnpm, ['install', '--frozen-lockfile']);
}

if (mode === 'ui') {
  run(pnpm, ['--dir', 'host/desktop/ui', 'dev']);
} else {
  run(pnpm, ['--dir', 'host/desktop/ui', 'build']);

  // An explicit override keeps an operator's own Hub namespace or metrics port.
  const stateDir = process.env.WHALEREIN_HUB_STATE_DIR ?? join(repoRoot, '.data', 'hub-dev');
  const metricsAddr = process.env.WHALEREIN_HUB_METRICS_ADDR ?? '127.0.0.1:9464';
  mkdirSync(stateDir, { recursive: true });

  console.log(`\nstate:       ${stateDir}`);
  console.log(`logs:        ${join(stateDir, 'host', 'logs')} (hub.jsonl.<date>)`);
  console.log(`diagnostics: http://${metricsAddr}/healthz`);
  console.log(`             http://${metricsAddr}/readyz`);
  console.log(`             http://${metricsAddr}/debug/state`);
  console.log(`             http://${metricsAddr}/metrics\n`);

  const cargoArgs = ['run', '-p', 'whalerein-hub-app'];
  if (appArgs.length > 0) cargoArgs.push('--', ...appArgs);

  const child = spawn('cargo', cargoArgs, {
    cwd: repoRoot,
    stdio: 'inherit',
    env: {
      ...process.env,
      WHALEREIN_HUB_STATE_DIR: stateDir,
      WHALEREIN_HUB_METRICS_ADDR: metricsAddr
    }
  });
  child.on('error', (error) => fail(`cargo could not start: ${error.message}`));
  child.on('exit', (code, signal) => {
    process.exitCode = code ?? (signal ? 1 : 0);
  });
}