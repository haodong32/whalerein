// Record the source bytes Node actually loads for the production App Server.
import { createHash } from 'node:crypto'
import { appendFileSync, readFileSync } from 'node:fs'
import { registerHooks } from 'node:module'
import { basename, dirname, join, relative } from 'node:path'
import { fileURLToPath } from 'node:url'

const output = process.env.WHALEREIN_FIXTURE_APP_SERVER_PROVENANCE
if (!output) throw new Error('App Server provenance output is required')

registerHooks({
  load(url, context, nextLoad) {
    const result = nextLoad(url, context)
    if (result.format !== 'module' || !url.startsWith('file:')) return result
    const filename = fileURLToPath(url)
    const directory = dirname(filename)
    const root = basename(directory) === 'src' ? dirname(directory) : directory
    let manifest
    try {
      manifest = JSON.parse(readFileSync(join(root, 'package.json'), 'utf8'))
    } catch (error) {
      if (error.code !== 'ENOENT') throw error
      return result
    }
    if (manifest.name === '@whalerein/dsh-app-server') {
      const digest = createHash('sha256').update(result.source).digest('hex')
      appendFileSync(output, JSON.stringify({ module: relative(root, filename), digest, pid: process.pid }) + '\n',
        { mode: 0o600 })
    }
    return result
  },
})
