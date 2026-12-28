/**
 * One ownership rule for top-level Sessions across the DSH plugin.
 *
 * DSH surfaces subagent children through their parent's catalog and side
 * conversations through their source Session. Neither is a top-level row, may
 * own questions, or emits independent session activity.
 */
export function isTopLevelOrigin(origin) {
  return origin !== 'subagent' && origin !== 'side'
}

export function isTopLevelSession(session) {
  return isTopLevelOrigin(session?.header?.origin)
}
