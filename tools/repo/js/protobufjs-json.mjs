#!/usr/bin/env node
// Generate the protobufjs static JSON descriptor for protocol tooling.
//
// Usage:
//   node protobufjs-json.mjs <proto-file> <output-json> [<resolve-from-dir>]
//
// protobufjs is resolved from the repository root so
// regeneration works offline without a global install.

import { writeFileSync, mkdirSync } from 'node:fs'
import { createRequire } from 'node:module'
import { dirname, resolve } from 'node:path'

const [protoPath, outPath, resolveFrom = process.cwd()] = process.argv.slice(2)
if (!protoPath || !outPath) {
  console.error('usage: protobufjs-json.mjs <proto-file> <output-json> [<resolve-from-dir>]')
  process.exit(2)
}

const require = createRequire(resolve(resolveFrom, 'package.json'))
let protobuf
try {
  protobuf = require('protobufjs')
} catch (error) {
  console.error(`cannot load protobufjs from ${resolveFrom}: ${error.message}`)
  process.exit(3)
}

const root = new protobuf.Root().loadSync(protoPath, { keepCase: true })
const json = root.toJSON({ keepComments: false })

mkdirSync(dirname(outPath), { recursive: true })
writeFileSync(outPath, JSON.stringify(json, null, 2) + '\n')
console.log(`wrote ${outPath}`)
