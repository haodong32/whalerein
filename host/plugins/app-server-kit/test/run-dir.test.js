import assert from 'node:assert/strict'
import { chmod, lstat, mkdir, mkdtemp, readFile, rm, symlink, writeFile } from 'node:fs/promises'
import { createServer } from 'node:net'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import { test } from 'node:test'

import {
  cleanupDeadEndpoints,
  defineProduct,
  ensurePrivateDirectory,
  isPrivateFile,
  legacyRuntimeDirectories,
  runtimeDirectory,
} from '../index.js'

const product = defineProduct({
  product: 'test',
  displayName: 'Test',
  projection: 'whalerein/app-server/v1',
  serverVersion: '0.1.0',
  runDirEnvs: ['TEST_APP_SERVER_RUN_DIR'],
  legacyRunDirs: {
    darwin: ['~/.old-test-as'],
    linux: ['${XDG_RUNTIME_DIR:-$HOME/.cache}/old-test-as'],
    win32: ['%LOCALAPPDATA%\\old-test-as\\run'],
  },
})

const POSIX = { skip: process.platform === 'win32' ? 'POSIX permissions only' : false }

test('selects the product runtime directory per platform and honors overrides', () => {
  assert.equal(runtimeDirectory({ product, env: {}, platform: 'darwin', home: '/home/a' }), join('/home/a', '.whalerein-as', 'test'))
  assert.equal(runtimeDirectory({ product, env: {}, platform: 'linux', home: '/home/a' }), join('/home/a', '.cache', 'whalerein-as', 'test'))
  assert.equal(
    runtimeDirectory({ product, env: { XDG_RUNTIME_DIR: '/runtime' }, platform: 'linux' }),
    join('/runtime', 'whalerein-as', 'test'),
  )
  assert.equal(
    runtimeDirectory({ product, env: { LOCALAPPDATA: '/runtime' }, platform: 'win32' }),
    join('/runtime', 'whalerein-app-server', 'run', 'test'),
  )
  assert.equal(
    runtimeDirectory({ product, env: {}, platform: 'win32', home: '/home/a' }),
    join('/home/a', 'AppData', 'Local', 'whalerein-app-server', 'run', 'test'),
  )
  // Generic override wins over the product env, which wins over defaults.
  assert.equal(runtimeDirectory({ product, env: { TEST_APP_SERVER_RUN_DIR: '/product' } }), resolve('/product'))
  assert.equal(
    runtimeDirectory({ product, env: { TEST_APP_SERVER_RUN_DIR: '/product', WHALEREIN_APP_SERVER_RUN_DIR: '/generic' } }),
    resolve('/generic'),
  )
  assert.throws(() => runtimeDirectory({}), /product spec/)
})

test('resolves legacy runtime directories from product path templates', () => {
  assert.deepEqual(
    legacyRuntimeDirectories({ product, env: {}, platform: 'darwin', home: '/home/a' }),
    ['/home/a/.old-test-as'],
  )
  assert.deepEqual(
    legacyRuntimeDirectories({ product, env: {}, platform: 'linux', home: '/home/a' }),
    ['/home/a/.cache/old-test-as'],
  )
  assert.deepEqual(
    legacyRuntimeDirectories({ product, env: { XDG_RUNTIME_DIR: '/run' }, platform: 'linux', home: '/home/a' }),
    ['/run/old-test-as'],
  )
  assert.deepEqual(
    legacyRuntimeDirectories({ product, env: { LOCALAPPDATA: '/local' }, platform: 'win32', home: '/home/a' })
      .map(path => path.includes('old-test-as')),
    [true],
  )
  // A missing environment variable makes the template unresolvable.
  assert.deepEqual(legacyRuntimeDirectories({ product, env: {}, platform: 'win32', home: '/home/a' }), [])
  assert.deepEqual(legacyRuntimeDirectories({ product, env: {}, platform: 'freebsd', home: '/home/a' }), [])
})

test('rejects linked, foreign-owned and overly permissive runtime directories', POSIX, async t => {
  const root = await mkdtemp(join(tmpdir(), 'app-server-kit-run-dir-'))
  t.after(() => rm(root, { recursive: true, force: true }))
  const real = join(root, 'real')
  const linked = join(root, 'linked')
  await mkdir(real, { mode: 0o700 })
  await symlink(real, linked)
  await assert.rejects(ensurePrivateDirectory(linked), /non-symlink/)
  await assert.rejects(ensurePrivateDirectory(real, process.getuid() + 1), /user-owned/)
  await chmod(real, 0o755)
  await assert.rejects(ensurePrivateDirectory(real), /0700/)
  await chmod(real, 0o700)
  await ensurePrivateDirectory(real)
  assert.equal((await lstat(real)).mode & 0o777, 0o700)
  assert.equal(await isPrivateFile(join(real, 'missing')), false)
  await writeFile(join(real, 'token'), 'x', { mode: 0o600 })
  assert.equal(await isPrivateFile(join(real, 'token')), true)
  await chmod(join(real, 'token'), 0o644)
  assert.equal(await isPrivateFile(join(real, 'token')), false)
})

import { execFile } from 'node:child_process'
import { promisify } from 'node:util'

const execFileAsync = promisify(execFile)

async function createDeadSocket(path) {
  // Spawn a child that binds a Unix domain socket and exits abruptly without
  // closing the server, leaving a real dead socket inode on disk.
  await execFileAsync(process.execPath, [
    '-e',
    "import('node:net').then(({ createServer }) => createServer().listen(process.argv[1], () => process.exit(0)))",
    path,
  ])
  await chmod(path, 0o600)
}

async function runtimeFixture(t) {
  const root = await mkdtemp(join(tmpdir(), 'app-server-kit-cleanup-'))
  t.after(() => rm(root, { recursive: true, force: true }))
  const directory = join(root, 'run')
  await mkdir(directory, { mode: 0o700 })
  return { root, directory }
}

test('removes dead same-user sockets together with their token', POSIX, async t => {
  const { directory } = await runtimeFixture(t)
  const socket = join(directory, 'aaaa-bbbb.sock')
  const token = join(directory, 'aaaa-bbbb.token')
  await createDeadSocket(socket)
  await writeFile(token, 'secret\n', { mode: 0o600 })
  const result = await cleanupDeadEndpoints({ directory, connectTimeoutMs: 50 })
  assert.deepEqual(result.removed.sort(), [socket, token].sort())
  assert.deepEqual(result.kept, [])
})

test('keeps live endpoints and their token while removing unrelated stale files', POSIX, async t => {
  const { directory } = await runtimeFixture(t)
  const live = join(directory, 'live-0001.sock')
  const liveToken = join(directory, 'live-0001.token')
  const dead = join(directory, 'dead-0002.sock')
  await writeFile(liveToken, 'secret\n', { mode: 0o600 })
  await createDeadSocket(dead)
  const server = createServer()
  t.after(() => server.close())
  await new Promise(resolveListen => server.listen(live, resolveListen))
  await chmod(live, 0o600)
  const result = await cleanupDeadEndpoints({ directory, connectTimeoutMs: 50 })
  assert.deepEqual(result.removed, [dead])
  assert.deepEqual(result.kept.sort(), [live, liveToken].sort())
  assert.equal((await lstat(live)).isSocket(), true)
})

test('never follows symlinks or removes regular files or entries with wrong ownership/mode', POSIX, async t => {
  const { root, directory } = await runtimeFixture(t)
  const target = join(root, 'target.sock')
  await writeFile(target, '', { mode: 0o600 })
  await symlink(target, join(directory, 'link-0003.sock'))
  await writeFile(join(directory, 'wide-0004.sock'), '', { mode: 0o600 })
  await chmod(join(directory, 'wide-0004.sock'), 0o644)
  await writeFile(join(directory, 'regular-0006.sock'), '', { mode: 0o600 })
  const result = await cleanupDeadEndpoints({ directory, connectTimeoutMs: 50 })
  assert.deepEqual(result.removed, [])
  assert.equal((await lstat(target)).size, 0)
  assert.equal((await lstat(join(directory, 'link-0003.sock'))).isSymbolicLink(), true)
  assert.deepEqual(
    result.kept.sort(),
    [
      join(directory, 'link-0003.sock'),
      join(directory, 'regular-0006.sock'),
      join(directory, 'wide-0004.sock'),
    ].sort(),
  )
})

test('reports unsafe directories and missing directories without throwing', POSIX, async t => {
  const { directory } = await runtimeFixture(t)
  const unsafe = await cleanupDeadEndpoints({ directory, uid: process.getuid() + 1 })
  assert.equal(typeof unsafe.unsafe, 'string')
  assert.deepEqual(unsafe.removed, [])
  await chmod(directory, 0o755)
  const permissive = await cleanupDeadEndpoints({ directory })
  assert.equal(typeof permissive.unsafe, 'string')
  await chmod(directory, 0o700)
  assert.deepEqual(await cleanupDeadEndpoints({ directory: join(directory, 'missing') }), { removed: [], kept: [] })
  assert.deepEqual(await cleanupDeadEndpoints({}), { removed: [], kept: [], unsafe: 'missing runtime directory' })
  const windows = await cleanupDeadEndpoints({ directory, platform: 'win32' })
  assert.equal(windows.skipped, 'windows')
})

test('removes an orphaned paired token only when the socket was proven dead', POSIX, async t => {
  const { directory } = await runtimeFixture(t)
  const orphanSocket = join(directory, 'pair-0005.sock')
  await createDeadSocket(orphanSocket)
  const orphanToken = join(directory, 'pair-0005.token')
  await writeFile(orphanToken, 'secret\n', { mode: 0o600 })
  const result = await cleanupDeadEndpoints({ directory, connectTimeoutMs: 50 })
  assert.deepEqual(result.removed.sort(), [orphanSocket, orphanToken].sort())
  assert.equal(await readFile(orphanToken, 'utf8').catch(() => null), null)
})
