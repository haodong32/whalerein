/**
 * OpenCode v2 plugin entry point.
 *
 * OpenCode v2 requires a default export definition object with `id` and
 * `setup(ctx)`. Returning a cleanup function ensures the Unix socket and event
 * pump shut down cleanly on location dispose or plugin reload.
 */

import { PLUGIN_ID } from './constants.js'
import { createAppServer } from './server.js'

export default {
  id: PLUGIN_ID,
  async setup(ctx, options) {
    const server = await createAppServer({ ctx, options: options ?? {} })
    return () => server.close()
  },
}
