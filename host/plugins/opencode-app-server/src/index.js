/**
 * OpenCode v2 plugin entry point.
 *
 * OpenCode v2 requires a default export definition object with `id` and
 * `setup(ctx)`. `attachWorkspace` shares one in-process App Server (`Local`)
 * across all opened workspace locations and cleans up cleanly on dispose.
 */

import { PLUGIN_ID } from './constants.js'
import { attachWorkspace } from './server.js'

export default {
  id: PLUGIN_ID,
  async setup(ctx, options) {
    return attachWorkspace({ ctx, options: options ?? {} })
  },
}
