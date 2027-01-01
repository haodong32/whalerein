"""Checks for the branch naming convention in docs/branches.md."""

from __future__ import annotations

import re
import sys

from .errors import RepoError

TYPES = ("feat", "fix", "docs", "test", "refactor", "chore", "ci")
RELEASE_TYPE = "release"
PROTECTED_BRANCHES = frozenset({"main"})
BRANCH_LIMIT = 64

_STANDARD_BRANCH = re.compile(rf"^({'|'.join(TYPES)})/[a-z0-9]+(?:-[a-z0-9]+)*$")
_RELEASE_BRANCH = re.compile(
    r"^release/(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)"
    r"(?:-rc\.(?:0|[1-9][0-9]*))?$"
)
_HEADS_PREFIX = "refs/heads/"


def branch_errors(name: str) -> list[str]:
    """Return naming problems for a single branch name."""
    if not name:
        return ["branch name is empty"]
    if name in PROTECTED_BRANCHES:
        return []
    errors: list[str] = []
    if len(name) > BRANCH_LIMIT:
        errors.append(f"branch name is {len(name)} characters; the limit is {BRANCH_LIMIT}")
    if _STANDARD_BRANCH.match(name) is None and _RELEASE_BRANCH.match(name) is None:
        errors.append(
            "branch must match `<type>/<slug>` (lowercase kebab-case) or `release/<version>` "
            "(`x.y.z` or `x.y.z-rc.N`, without leading zeros). "
            f"type is {', '.join(TYPES)}, or {RELEASE_TYPE}. "
            "Rename with `git branch -m <new-name>`"
        )
    return errors


def pre_push_errors(stdin_text: str) -> list[str]:
    """Validate branch refs received on stdin by a git pre-push hook."""
    errors: list[str] = []
    for raw_line in stdin_text.splitlines():
        line = raw_line.strip()
        if not line:
            continue
        parts = line.split()
        if len(parts) != 4:
            errors.append(f"malformed pre-push ref line: {line}")
            continue
        local_ref, local_sha, remote_ref, _remote_sha = parts
        if local_ref == "(delete)" or (local_sha and set(local_sha) == {"0"}):
            continue
        branches: list[str] = []
        for ref in (local_ref, remote_ref):
            if ref.startswith(_HEADS_PREFIX):
                branch = ref.removeprefix(_HEADS_PREFIX)
                if branch not in branches:
                    branches.append(branch)
        for branch in branches:
            for problem in branch_errors(branch):
                errors.append(f"branch `{branch}`: {problem}")
    return errors


def main(argv: list[str] | None = None, stdin_text: str | None = None) -> int:
    from .output import Output

    arguments = sys.argv[1:] if argv is None else argv
    out = Output()
    try:
        if arguments:
            errors: list[str] = []
            for name in arguments:
                for problem in branch_errors(name):
                    errors.append(f"branch `{name}`: {problem}")
        else:
            payload = sys.stdin.read() if stdin_text is None else stdin_text
            errors = pre_push_errors(payload)
        for error in errors:
            out.error(error)
        return int(bool(errors))
    except (RepoError, OSError) as exc:
        out.error(str(exc))
        return 1


if __name__ == "__main__":  # pragma: no cover
    raise SystemExit(main())
