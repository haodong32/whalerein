"""Suggest the smallest validation commands for the current change set."""

from __future__ import annotations

import subprocess
from pathlib import Path

from . import ci
from .errors import RepoError

# Integration targets keyed by changed path prefix; mirrors docs/testing.md.
INTEGRATION_HINTS = (
    (("proto/",), ("./repo check proto", "./repo test protocol")),
    (("services/access/internal/store/",), ("./repo test storage",)),
    (
        ("deploy/mosquitto/", "services/access/internal/broker/"),
        ("./repo test transport",),
    ),
    (("host/plugins/dsh-app-server/",), ("./repo test native-dsh",)),
)


def _git(root: Path, *args: str, nul: bool = True) -> list[str]:
    result = subprocess.run(["git", *args], cwd=root, capture_output=True, check=False)
    if result.returncode:
        raise RepoError("git " + " ".join(args[:2]) + " failed: " + result.stderr.decode().strip())
    separator = "\0" if nul else "\n"
    return [item for item in result.stdout.decode().split(separator) if item]


def working_paths(root: Path, base: str) -> list[str]:
    """Paths changed since the merge base, including uncommitted and untracked files."""
    fork = _git(root, "merge-base", base, "HEAD", nul=False)
    start = fork[0].strip() if fork else base
    tracked = _git(root, "diff", "--name-only", "--no-renames", "-z", start, "--")
    untracked = _git(root, "ls-files", "--others", "--exclude-standard", "-z")
    return sorted(set(tracked) | set(untracked))


def suggest(root: Path, paths: list[str]) -> dict:
    groups = ci.plan(root, paths)["include"]
    projects = [identity for group in groups for identity in group["projects"]]
    iterate = [f"./repo check {identity}" for identity in projects]
    final = [f"./repo test {identity} --coverage" for identity in projects]
    shared = {entry["id"] for entry in ci._project_entries(root)} - {ci.ANDROID_STATE}
    if projects and shared <= set(projects):
        # Every shared project is affected (e.g. tools/repo or CI inputs); the
        # JDK-only android-state project is selected only by its own sources.
        iterate = ["./repo check"]
        final = ["./repo test --coverage"]
    integration = []
    for prefixes, commands in INTEGRATION_HINTS:
        if any(path.startswith(prefixes) for path in paths):
            integration.extend(command for command in commands if command not in integration)
    notes = []
    if paths and not projects:
        notes.append("No registered project is affected; review links and run git diff --check.")
    if any(path.startswith("apps/ios/") for path in paths):
        notes.append("iOS changes use ./repo test ios-unit on macOS; see docs/ios.md.")
    if any(path.startswith("apps/android/") for path in paths):
        notes.append("Android device suites are explicit targets; see apps/android/README.md.")
    return {
        "changed": paths,
        "projects": projects,
        "iterate": iterate,
        "final": final,
        "integration": integration,
        "notes": notes,
    }
