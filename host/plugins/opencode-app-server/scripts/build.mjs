/**
 * Build the distributable single-file ESM plugin bundle.
 *
 * The App Server kit is bundled into the artifact so OpenCode only ever loads
 * one file from `<config>/opencode/plugins/`; the first line is the metadata
 * marker the Hub adapter parses without executing the bundle. Output is
 * deterministic and depends on no working directory, so both `pnpm --filter
 * @whalerein/opencode-app-server build` and CI's plain `node scripts/build.mjs`
 * produce the same bytes.
 */

import { mkdir, readFile, rm } from 'node:fs/promises'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

import { build } from 'esbuild'

export const PLUGIN_FILE = 'whalerein-opencode-app-server.mjs'
export const OUTPUT_DIRECTORY = 'dist'

/** Package root, independent of `process.cwd()`. */
export function packageRoot() {
  return dirname(dirname(fileURLToPath(import.meta.url)))
}

/** The metadata marker parsed by the Hub without executing the plugin. */
export function metadataLine(version) {
  return `// whalerein-plugin version=${version} protocol=1 projection=whalerein/app-server/v1 product=opencode`
}

async function main() {
  const root = packageRoot()
  const manifest = JSON.parse(await readFile(join(root, 'package.json'), 'utf8'))
  const outfile = join(root, OUTPUT_DIRECTORY, PLUGIN_FILE)
  await rm(join(root, OUTPUT_DIRECTORY), { recursive: true, force: true })
  await mkdir(join(root, OUTPUT_DIRECTORY), { recursive: true })
  await build({
    absWorkingDir: root,
    entryPoints: [join(root, 'src', 'index.js')],
    outfile,
    bundle: true,
    format: 'esm',
    platform: 'node',
    target: 'node20',
    banner: { js: metadataLine(manifest.version) },
    // The kit is resolved from the workspace source, not from an installed
    // node_modules graph, so a CI `pnpm install` layout change cannot silently
    // leave the transport unbundled.
    alias: { '@whalerein/app-server-kit': join(root, '..', 'app-server-kit', 'index.js') },
    legalComments: 'none',
    charset: 'utf8',
    minify: false,
    sourcemap: false,
    treeShaking: true,
    logLevel: 'silent',
  })
}

await main()
