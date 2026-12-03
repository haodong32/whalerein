import { createHash } from 'node:crypto'
import { readFileSync, readdirSync } from 'node:fs'

export const BUILD_ID = (() => {
  const root = new URL('../', import.meta.url)
  const files = ['index.js', 'package.json', 'cordis.patch.yml']
  for (const file of readdirSync(new URL('src/', root))) {
    if (file.endsWith('.js')) files.push(`src/${file}`)
  }
  const hash = createHash('sha256')
  for (const file of files.sort()) {
    hash.update(file).update('\0').update(createHash('sha256').update(readFileSync(new URL(file, root))).digest())
  }
  return hash.digest('hex')
})()
