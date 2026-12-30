import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import { readFile, rm, stat } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { spawnSync } from 'node:child_process'
import { test } from 'node:test'
import { pathToFileURL } from 'node:url'

import { PLUGIN_ID } from '../src/constants.js'

const PACKAGE_ROOT = new URL('..', import.meta.url).pathname
const OUT = join(PACKAGE_ROOT, 'dist', 'whalerein-opencode-app-server.mjs')
const BUILD = join(PACKAGE_ROOT, 'scripts', 'build.mjs')
const manifest = JSON.parse(await readFile(new URL('../package.json', import.meta.url), 'utf8'))
const metadata = `// whalerein-plugin version=${manifest.version} protocol=1 projection=whalerein/app-server/v1 product=opencode`

function build(cwd) {
  const result = spawnSync(process.execPath, [BUILD], { cwd, encoding: 'utf8' })
  assert.equal(result.status, 0, result.stderr)
  return result
}

function importSpecifiers(source) {
  const specifiers = []
  const patterns = [
    /^\s*import\s+[^;]*?\bfrom\s+["']([^"']+)["']/gm,
    /^\s*import\s+["']([^"']+)["']/gm,
    /^\s*export\s+[^;]*?\bfrom\s+["']([^"']+)["']/gm,
    /^\s*import\s*\(\s*["']([^"']+)["']\s*\)/gm,
  ]
  for (const pattern of patterns) {
    for (const match of source.matchAll(pattern)) specifiers.push(match[1])
  }
  return specifiers
}

test('the build script produces a self-contained deterministic ESM bundle', async () => {
  assert.equal(manifest.scripts.build, 'node scripts/build.mjs')
  assert.equal(manifest.main, 'dist/whalerein-opencode-app-server.mjs')
  await rm(OUT, { force: true })
  build(PACKAGE_ROOT)
  const first = await readFile(OUT, 'utf8')
  assert.ok((await stat(OUT)).size > 80_000)
  const lines = first.split('\n')
  assert.equal(lines[0], metadata)

  const specifiers = importSpecifiers(first)
  assert.ok(specifiers.length > 0)
  for (const specifier of specifiers) {
    assert.match(specifier, /^node:/, `unexpected import ${specifier}`)
  }
  assert.equal(/from\s+["']@whalerein\/app-server-kit["']/.test(first), false)
  assert.equal(/import\(\s*["']@whalerein\/app-server-kit["']\s*\)/.test(first), false)
  assert.equal(/from\s+["']\.{1,2}\//.test(first), false)
  assert.equal(/require\(/.test(first), false)

  // Deterministic output (no timestamps or path-dependent bytes).
  const before = createHash('sha256').update(first).digest('hex')
  build(PACKAGE_ROOT)
  const second = await readFile(OUT, 'utf8')
  assert.equal(createHash('sha256').update(second).digest('hex'), before)

  // The artifact exports the OpenCode v2 plugin definition `{ id, setup }`.
  const module = await import(`${pathToFileURL(OUT).href}?v=${before}`)
  assert.deepEqual(Object.keys(module), ['default'])
  assert.equal(module.default.id, PLUGIN_ID)
  assert.equal(typeof module.default.setup, 'function')
})

test('the build script is independent of the working directory', async () => {
  build(tmpdir())
  const source = await readFile(OUT, 'utf8')
  assert.equal(source.split('\n')[0], metadata)
  const mod = await import(`${pathToFileURL(OUT).href}?cwd=${Date.now()}`)
  assert.equal(typeof mod.default.setup, 'function')
})
