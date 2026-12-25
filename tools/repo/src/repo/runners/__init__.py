"""Native execution modules; no dynamic plugin loading."""


def blocked_missing_tool(scope, tool):
    """Record an unspawnable executable as a prerequisite block, not a test failure.

    Every collector shares this observation so `./repo test` reports exit 3 /
    `tool_missing` consistently instead of turning a missing tool into a
    failing suite (or retaining a raw native 127).
    """
    scope["exit_code"] = 3
    scope["errors"] = [f"required tool not found: {tool}"]
    return scope
