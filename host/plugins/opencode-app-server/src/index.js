/**
 * OpenCode plugin entry point.
 *
 * OpenCode invokes *every exported function* of a plugin module and fails the
 * module if it also exports a non-function value, so this file exports exactly
 * one default async function and nothing else. Helpers live in `src/`.
 */

import { createAppServer } from './server.js'

export default async function opencodeAppServerPlugin(input, options) {
  const server = await createAppServer({ input, options: options ?? {} })
  return server.hooks
}
