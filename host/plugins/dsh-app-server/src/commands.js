/**
 * DSH composer `/` catalog: native host commands plus user-invocable skills.
 *
 * The wire contract is the WhaleRein App Server Protocol v1 `commands.list`
 * method. Entries come only from DSH's own registries: `ctx.commands` (the
 * host command runtime) and `ctx.sessionSkillCatalog` (the Session-addressed
 * skill catalog). Nothing here invents, renames or localizes a description.
 */
import { ERROR, rpcError } from './constants.js'

/** Resolve one optional Cordis service without failing on an unreadable one. */
function optionalService(ctx, name) {
  try {
    const value = ctx.get?.(name)
    if (value !== undefined) return value
  } catch {
    // Fall through to the direct property for plain test/embedded contexts.
  }
  try {
    return ctx[name]
  } catch {
    return undefined
  }
}

/** DSH's own slash-command grammar (name, then end/whitespace). */
const COMMAND_LINE = /^\/([a-z][a-z0-9_-]*)(?=$|[\t\n\r ])/u

/**
 * Parse one submitted line as a native command line.
 * @param line - exact submitted text.
 * @returns the command name and its verbatim raw input, or undefined for prose.
 */
function parseCommandLine(line) {
  const match = COMMAND_LINE.exec(line)
  if (match === null) return undefined
  return { name: match[1], rawInput: line.slice(match[0].length) }
}

/**
 * Create the DSH composer catalog bridge.
 *
 * The catalog is session-scoped because DSH resolves both commands and skills
 * from one Session composition. A profile that binds neither registry (or
 * cannot resolve an Agent) does not advertise `commands.list` at all.
 *
 * @param ctx - Cordis context carrying the optional native services.
 * @param controller - `sessionController` (needs `resolveAgent`).
 * @returns catalog operations plus capability facts.
 */
export function createCommandCatalog(ctx, controller) {
  const commands = optionalService(ctx, 'commands')
  const skills = optionalService(ctx, 'sessionSkillCatalog')
  const canListCommands =
    typeof commands?.list === 'function' && typeof commands?.find === 'function' &&
    typeof commands?.execute === 'function'
  const canListSkills = typeof skills?.list === 'function'
  const canResolve = typeof controller?.resolveAgent === 'function'
  const supported = canResolve && (canListCommands || canListSkills)

  async function agentFor(sessionId) {
    return controller.resolveAgent(sessionId)
  }

  /**
   * Read the catalog for one Session (`commands.list`).
   * @param params - wire params carrying `session_id`.
   * @param signal - caller cancellation.
   * @returns the RFC v1 catalog result.
   */
  async function list(params, signal) {
    const sessionId = typeof params?.session_id === 'string' ? params.session_id : ''
    if (sessionId === '') {
      // DSH composition (and therefore both catalogs) is Session-addressed;
      // there is no proven instance-wide catalog to return.
      throw rpcError(ERROR.INVALID_PARAMS, 'commands.list requires session_id for this product')
    }
    const entries = []
    if (canListCommands) {
      // A command catalog requires the live Agent composition: scoped command
      // layers hang off `agent.ctx`, exactly like DSH's own `commands.list`.
      const agent = await agentFor(sessionId)
      signal.throwIfAborted()
      for (const descriptor of commands.list(agent)) {
        entries.push({
          id: `command:${descriptor.name}`,
          triggerName: descriptor.name,
          description: descriptor.description,
          kind: 'command',
          // A command that declares no free-form input runs directly on select.
          instant: descriptor.input === undefined,
        })
      }
    }
    signal.throwIfAborted()
    if (canListSkills) {
      // The skill catalog is cold-readable: it resolves the Session composition
      // without activating a cold Agent.
      const value = await skills.list({ sessionId }, signal)
      for (const skill of value?.skills ?? []) {
        entries.push({
          id: `skill:${skill.name}`,
          triggerName: skill.name,
          description: skill.description,
          kind: 'skill',
          // A skill fills the composer with `/name`; it never runs on selection.
          instant: false,
        })
      }
    }
    return { entries }
  }

  /**
   * Resolve one submitted command line against the native command registry.
   * @param sessionId - target Session identity.
   * @param line - exact submitted text.
   * @param signal - caller cancellation.
   * @returns the resolved Agent and line, or null when the line is prose.
   */
  async function resolve(sessionId, line, signal) {
    if (!canListCommands) return null
    const parsed = parseCommandLine(line)
    if (parsed === undefined) return null
    const agent = await agentFor(sessionId)
    signal.throwIfAborted()
    if (commands.find(agent, parsed.name) === undefined) return null
    return { agent, line }
  }

  /**
   * Run one resolved native command. Returns the native execution, or
   * undefined when the command disappeared between resolution and dispatch.
   */
  async function execute(agent, line, signal) {
    return commands.execute(agent, line, [], signal)
  }

  return { supported, list, resolve, execute }
}
