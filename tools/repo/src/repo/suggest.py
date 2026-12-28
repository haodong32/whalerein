"""Suggest the smallest validation commands for the current change set."""

from __future__ import annotations

import subprocess
from pathlib import Path

from . import ci
from .errors import RepoError
from .integration_targets import LEAVES

ACCESS_FLOW = tuple(
    f"services/access/internal/{name}/"
    for name in (
        "admission",
        "auth",
        "authority",
        "control",
        "enforce",
        "line",
        "meter",
        "pairing",
        "payload",
        "policy",
        "query",
        "relay",
        "requests",
        "route",
        "s3payload",
        "standalone",
        "store",
    )
)

# (path prefixes, command, reason); mirrors docs/testing.md. A hint is a
# candidate to consider, not a requirement: narrow with --only while iterating.
INTEGRATION_HINTS = (
    (("proto/",), "./repo check proto", "schema or generated bindings"),
    (("proto/",), "./repo test protocol", "cross-language wire vectors"),
    (
        ("services/access/internal/ws/", "host/hub/src/transport/", "crates/core/src/access/"),
        "./repo test transport",
        "WebSocket connection or framing",
    ),
    (
        (
            *ACCESS_FLOW,
            "apps/cli/",
            "crates/core/",
            "host/hub/",
            "host/adapters/",
        ),
        "./repo test chain",
        "CLI/Access/Rust Host request flow, approval, dedupe or recovery",
    ),
    (
        ("host/plugins/dsh-app-server/", "host/adapters/dsh/"),
        "./repo test native-dsh",
        "real DSH adapter, session or browser behavior (highest cost)",
    ),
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
    integration: list[str] = []
    reasons: dict[str, str] = {}

    def add(command: str, reason: str) -> None:
        if command not in reasons:
            integration.append(command)
            reasons[command] = reason

    for prefixes, command, reason in INTEGRATION_HINTS:
        if any(path.startswith(prefixes) for path in paths):
            add(command, reason)
    for leaf, spec in LEAVES.items():
        if any(path in spec.paths for path in paths):
            add(f"./repo test {leaf}", "an integration case in this leaf changed")
    notes = []
    platform_owned = any(
        path.startswith(("apps/ios/", "apps/android/", "host/desktop/ui/")) for path in paths
    )
    if paths and not projects and not platform_owned:
        notes.append("No registered project is affected; review links and run git diff --check.")
    if any(path.startswith("apps/ios/") for path in paths):
        notes.append(
            "iOS changes use ./repo test ios-unit (and ./repo test ios-snapshot for UI changes) "
            "on macOS; see docs/ios.md."
        )
    if any(path.startswith("host/desktop/ui/") for path in paths):
        notes.append("Hub UI changes use ./repo test hub-snapshot; see docs/testing.md.")
    if any(path.startswith("apps/android/") for path in paths):
        notes.append("Android device suites are explicit targets; see apps/android/README.md.")
    return {
        "changed": paths,
        "projects": projects,
        "iterate": iterate,
        "final": final,
        "integration": integration,
        "integration_reasons": reasons,
        "notes": notes,
    }
