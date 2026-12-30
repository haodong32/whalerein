import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import { readFile, rm, stat } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { spawnSync } from 'node:child_process'
import { test } from 'node:test'
import { pathToFileURL } from 'node:url'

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
  assert.ok((await stat(OUT)).size > 100_000)
  const lines = first.split('\n')
  assert.equal(lines[0], metadata)
  assert.equal(lines[0], `// whalerein-plugin version=${manifest.version} protocol=1 projection=whalerein/app-server/v1 product=opencode`)

  // The artifact imports only Node builtins and has no module dependency on the
  // kit or on a relative path: everything product-neutral is bundled.
  const specifiers = importSpecifiers(first)
  assert.ok(specifiers.length > 0)
  for (const specifier of specifiers) {
    assert.match(specifier, /^node:/, `unexpected import ${specifier}`)
  }
  assert.equal(/from\s+["']@whalerein\/app-server-kit["']/.test(first), false)
  assert.equal(/import\(\s*["']@whalerein\/app-server-kit["']\s*\)/.test(first), false)
  assert.equal(/from\s+["']\.{1,2}\//.test(first), false)
  assert.equal(/require\(/.test(first), false)

  // Exactly one export statement, and it is the default plugin function.
  const exports = [...first.matchAll(/^export\s*(\{[^}]*\}|default\b[^\n]*|const\b|function\b|class\b)/gm)]
  assert.equal(exports.length, 1)
  assert.match(exports[0][1], /as default|default\b/)
  assert.equal((first.match(/\bas default\b/g) ?? []).length, 1)

  // Deterministic output (no timestamps or path-dependent bytes).
  const before = createHash('sha256').update(first).digest('hex')
  build(PACKAGE_ROOT)
  const second = await readFile(OUT, 'utf8')
  assert.equal(createHash('sha256').update(second).digest('hex'), before)

  // The artifact loads as a module whose only export is the plugin function.
  const module = await import(`${pathToFileURL(OUT).href}?v=${before}`)
  assert.deepEqual(Object.keys(module), ['default'])
  assert.equal(typeof module.default, 'function')
})

test('the build script is independent of the working directory', async () => {
  build(tmpdir())
  const source = await readFile(OUT, 'utf8')
  assert.equal(source.split('\n')[0], metadata)
  assert.equal(typeof (await import(`${pathToFileURL(OUT).href}?cwd=${Date.now()}`)).default, 'function')
})
