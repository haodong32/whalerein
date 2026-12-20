"""Select affected CI projects from the repository inventory and native dependencies."""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
import tomllib
from pathlib import Path

ANDROID_STATE = "android-state"

# The JDK-only state module is selected by its own source, its shared Android
# Gradle inputs and the Gradle wrapper. Application, bridge and device-suite
# changes belong to the explicit Android workflow, not to ordinary project
# selection.
ANDROID_STATE_INPUTS = (
    "apps/android/state/",
    "apps/android/gradle/",
    "apps/android/gradlew",
    "apps/android/gradlew.bat",
)

# Inputs that can change the native Android build. Device suites share them
# with the Core bridge, so an explicitly requested full run must not skip a
# Core, mobile-binding or protocol change. Ordinary PR pushes never reach this
# filter unless the run-full-ci label event requests the heavy tier.
ANDROID_DEVICE_INPUTS = (
    "apps/android/",
    "crates/stream-markdown-core/",
    "crates/stream-markdown-math/",
    "proto/",
    "tools/repo/src/repo/runners/android.py",
    "tools/repo/src/repo/runners/kotlin.py",
    ".github/workflows/full-ci.yml",
)

# Inputs that can change the iOS application or the lane that verifies it. A
# pull request touching them runs the unit plan, which compiles the prod
# Release configuration, scans the surface and runs the channel contract.
IOS_APP_INPUTS = (
    "apps/ios/",
    "tools/repo/",
    "repo",
    ".github/workflows/ios.yml",
    ".github/actions/select-ios-simulator/",
)

# Inputs that only feed the XCFramework. A pull request touching them rebuilds
# the simulator bindings instead of the app plan: a Rust, protocol or
# dependency change cannot introduce a Release-only Swift break, and the full
# matrix still runs on main, the merge queue, nightly and dispatch. The
# application path set above stays authoritative for the heavier plan.
IOS_BINDING_INPUTS = (
    "contracts/client-environment/",
    "proto/",
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
)


def _project_entries(root: Path) -> list[dict]:
    return tomllib.loads((root / "tools/repo/projects.toml").read_text())["projects"]


def _mobile_project_inputs(root: Path) -> tuple[str, ...]:
    entries = {entry["id"]: entry for entry in _project_entries(root)}
    pending = ["core"]
    sources = {}
    while pending:
        identity = pending.pop()
        if identity not in sources:
            entry = entries[identity]
            sources[identity] = entry["path"] + "/"
            pending.extend(entry.get("depends_on", []))
    return tuple(sources.values())


def plan(root: Path, paths: list[str]) -> dict:
    entries = _project_entries(root)
    ids = {p["id"] for p in entries}
    # Shared build inputs and unknown configuration keep their conservative
    # all-project behavior, but never schedule Android-only work from unrelated
    # Rust, protocol or tooling changes.
    shared = ids - {ANDROID_STATE}
    selected = set()
    for path in paths:
        if path.endswith(".md") or path.startswith(
            ("docs/", ".local-docs/", "apps/ios/", "tools/ios-stack/")
        ):
            # The iOS application and its local stack have their own macOS workflow.
            continue
        owners = {
            p["id"]
            for p in entries
            if any(
                path == s or path.startswith(s + "/")
                for s in (p.get("sources") or [p["path"]])
                if s != "."
            )
        }
        if path.startswith(ANDROID_STATE_INPUTS):
            owners.add(ANDROID_STATE)
        elif path.startswith("apps/android/"):
            # Only the JVM state project is registered; app/bridge changes run
            # through the explicit heavy Android workflow.
            pass
        elif path.startswith("contracts/client-environment/"):
            owners.add("core")
        elif path.startswith(("proto/", "tests/fixtures/")):
            owners |= shared
        elif path in ("Cargo.toml", "Cargo.lock"):
            owners |= {p["id"] for p in entries if p["kind"] == "rust"}
        elif path in ("go.mod", "go.sum"):
            owners.add("access")
        elif path in ("package.json", "pnpm-lock.yaml", "pnpm-workspace.yaml"):
            owners |= {p["id"] for p in entries if p["kind"] == "node"}
        elif path.startswith(
            ("tools/repo/", ".github/", "tests/integration/", "tests/e2e/", "deploy/")
        ):
            owners |= shared
        elif not owners:
            # Unknown build/configuration inputs must not silently skip validation.
            owners |= shared
        selected |= owners
    while True:
        expanded = selected | {
            p["id"] for p in entries if selected.intersection(p.get("depends_on", []))
        }
        if expanded == selected:
            break
        selected = expanded
    groups = []
    for kind in ("rust", "go", "node", "kotlin", "python"):
        projects = [p["id"] for p in entries if p["kind"] == kind and p["id"] in selected]
        if projects:
            groups.append({"kind": kind, "projects": projects})
    return {"include": groups}


def changed_paths(root: Path, base: str, head: str) -> list[str]:
    if not base or set(base) == {"0"}:
        return [".github/workflows/ci.yml"]  # New branch: conservative full validation.
    result = subprocess.run(
        ["git", "diff", "--name-only", "--no-renames", "-z", base, head, "--"],
        cwd=root,
        check=True,
        capture_output=True,
    )
    return result.stdout.decode().rstrip("\0").split("\0") if result.stdout else []


def native_plan(root: Path, paths: list[str]) -> dict:
    rust = list(
        next(
            (
                group["projects"]
                for group in plan(root, paths)["include"]
                if group["kind"] == "rust"
            ),
            [],
        )
    )
    # The standalone Windows workflow owns the pipe's native x64 and ARM64
    # tests. Here macOS exercises the executable's unsupported-platform path.
    windows = [identity for identity in rust if identity != "dsh-app-server-pipe"]
    return {
        "include": [
            {"os": os, "projects": projects}
            for os, projects in (("macos-26", rust), ("windows-2025", windows))
            if projects
        ]
    }


def _matches(path: str, inputs: tuple[str, ...]) -> bool:
    return any(path == item or (item.endswith("/") and path.startswith(item)) for item in inputs)


def android_device_selected(root: Path, paths: list[str]) -> bool:
    """Whether a path set requires the explicit Android device/bridge tier."""
    inputs = ANDROID_DEVICE_INPUTS + _mobile_project_inputs(root)
    return any(_matches(path, inputs) for path in paths)


def android_device_changes(
    root: Path, event: str, action: str, label: str, paths: list[str]
) -> bool:
    """Apply the label-versus-push policy to the Android device path filter."""
    if event == "pull_request" and (action != "labeled" or label != "run-full-ci"):
        return False
    if event in ("pull_request", "merge_group"):
        return android_device_selected(root, paths)
    if event in ("workflow_dispatch", "schedule", "push"):
        return True
    return False


IOS_TEST_ONLY_INPUTS = (
    "apps/ios/WhaleReinTests/",
    "apps/ios/WhaleReinUITests/",
    "apps/ios/WhaleReinIntegrationTests/",
)


def ios_build_selected(root: Path, paths: list[str]) -> bool:
    """Whether an iOS path set changes the application or the lane itself."""
    return any(not path.endswith(".md") and _matches(path, IOS_APP_INPUTS) for path in paths)


def ios_bindings_selected(root: Path, paths: list[str]) -> bool:
    """Whether an iOS path set only needs the simulator XCFramework rebuilt."""
    inputs = IOS_BINDING_INPUTS + _mobile_project_inputs(root)
    return any(not path.endswith(".md") and _matches(path, inputs) for path in paths)


def ios_release_scan_selected(paths: list[str]) -> bool:
    """Whether a PR's iOS changes can affect the Release-configured app binary."""
    relevant = [
        path for path in paths if not path.endswith(".md") and _matches(path, IOS_APP_INPUTS)
    ]
    if not relevant:
        return True
    return any(not _matches(path, IOS_TEST_ONLY_INPUTS) for path in relevant)


def ios_light(event: str, action: str, label: str) -> bool:
    """Whether the event takes the pull-request matrix.

    A pull request keeps the unit plan, which also builds the Release
    configuration for the surface scan; a ``run-full-ci`` label event asks for
    the full suite instead.
    """
    return event == "pull_request" and (action != "labeled" or label != "run-full-ci")


# ``runner`` selects a GitHub-hosted macOS image, ``xcode`` the Xcode installed
# on it, and ``ios_major`` the simulator runtime the plan requires. A lane is
# one tuple, so a job cannot request an Xcode that its image does not carry;
# GitHub installs exactly one Xcode major per macOS image, and only the
# per-Xcode image carries the newest one.
IOS_PRIMARY = {"runner": "xcode-27", "xcode": "27.2", "ios_major": "27"}
IOS_BASELINE = {"runner": "macos-15", "xcode": "16.4", "ios_major": "18"}


def _ios_job(
    name: str, target: str, lane: dict[str, str], shard: str = "", release_scan: bool = False
) -> dict:
    return {
        "name": name,
        "target": target,
        "shard": shard,
        "release_scan": release_scan,
        **lane,
    }


def ios_matrix(suite: str = "", light: bool = False, release_scan: bool = True) -> dict:
    """The native iOS job matrix for a workflow dispatch suite or pull request.

    The light matrix keeps the unit plan only. That plan compiles the Release
    configuration for the surface scan, which no Debug-only run ever compiles.
    The stack integration plan has its own job and runner, so it is never part
    of the native unit/UI matrix.

    Every lane is explicit so the workflow cannot fall back to an image that
    lacks the Xcode or the simulator runtime a plan needs.
    """
    if suite == "integration":
        return {"include": []}
    jobs = [_ios_job("unit", "ios-unit", IOS_PRIMARY, release_scan=release_scan)]
    if light:
        return {"include": jobs}
    if suite == "smoke":
        jobs.append(_ios_job("smoke", "ios-ui-smoke", IOS_PRIMARY))
    elif suite != "unit":
        jobs.append(_ios_job("unit-ios18", "ios-unit", IOS_BASELINE))
        for index in range(1, 5):
            jobs.append(_ios_job(f"ui-{index}", "ios-ui", IOS_PRIMARY, shard=f"{index}/4"))
    return {"include": jobs}


def ios_changes(
    root: Path, event: str, action: str, label: str, suite: str, paths: list[str]
) -> tuple[bool, bool, bool]:
    """Return ``(build, bindings, integration)`` for the iOS workflow event.

    A pull request that touches the application or its CI lane runs the unit
    plan. One that only touches the XCFramework inputs rebuilds the simulator
    bindings: that is enough to catch a Rust, protocol or dependency break
    without waiting for the full app plan. ``main``, the merge queue, nightly
    and dispatch still ask for the whole matrix, which keeps the heavier plan
    authoritative for every shared input.
    """
    if ios_light(event, action, label):
        # Debug-only Swift cannot reach a Release configuration that does not
        # compile, but only app-owned inputs can introduce that break.
        if ios_build_selected(root, paths):
            return True, False, False
        return False, ios_bindings_selected(root, paths), False
    if event in ("pull_request", "merge_group"):
        build = ios_build_selected(root, paths) or ios_bindings_selected(root, paths)
    elif event in ("workflow_dispatch", "schedule", "push"):
        build = suite != "integration"
    else:
        build = False
    integration = event == "schedule" or (event == "workflow_dispatch" and suite == "integration")
    return build, False, integration


def run_projects(root: Path, projects: list[str]) -> None:
    from .projects import load_projects, select_projects
    from .targets import project_target_name

    selected = select_projects(load_projects(root), projects)
    if not projects:
        raise ValueError("CI requires explicit projects")
    for operation in ("check", "build", "test"):
        supported = [p.id for p in selected if operation in p.capabilities]
        failure = None
        for identity in supported:
            target = project_target_name(operation, identity)
            command = [sys.executable, "-m", "repo", operation, target]
            if operation == "test":
                command += ["--coverage"]
            try:
                subprocess.run(command, cwd=root, check=True)
            except subprocess.CalledProcessError as exc:
                if exc.returncode in (-2, 130):
                    raise
                failure = failure or exc
        if failure is not None:
            raise failure


def run_quick(root: Path, projects: list[str]) -> None:
    """Run bounded iteration checks without Rust compilation or coverage passes."""
    from .projects import load_projects, select_projects
    from .runners import rust

    if not projects:
        raise ValueError("CI requires explicit projects")
    selected = select_projects(load_projects(root), projects)
    for project in selected:
        if project.kind == "rust":
            for step in rust.steps(project, "quick"):
                subprocess.run(list(step.argv), cwd=step.cwd, check=True)
        else:
            for operation in ("check", "test"):
                if operation in project.capabilities:
                    subprocess.run(
                        [sys.executable, "-m", "repo", operation, project.id],
                        cwd=root,
                        check=True,
                    )


def native_commands(root: Path, matrix: dict) -> list[list[str]]:
    """Native unit commands for a non-Linux runner.

    The macOS and Windows jobs cannot use ``./repo`` for execution: its
    streaming process runner relies on POSIX process groups and selector
    support for pipes. They still honor the Linux job's affected-project
    selection, so each selected project maps to its native unit command. These
    jobs intentionally do not measure coverage; Linux remains the coverage
    gate and the platform jobs prove OS-gated behavior.
    """
    from .projects import go_test_paths, load_projects, select_projects

    groups = matrix.get("include", [])
    identities = [identity for group in groups for identity in group.get("projects", [])]
    if not identities:
        return []
    selected = select_projects(load_projects(root), identities)
    commands: list[list[str]] = []
    for project in selected:
        if project.kind == "rust":
            commands.append(["cargo", "test", "--package", project.name])
        elif project.kind == "go":
            commands.append(["go", "test", *go_test_paths(project)])
        elif project.kind == "node":
            commands.append(["pnpm", "--filter", project.name, "test"])
        elif project.kind == "python":
            commands.append(["uv", "run", "--project", "tools/repo", "pytest", "tools/repo/tests"])
    return commands


def run_native(root: Path, matrix: dict) -> None:
    """Run every selected project's native unit tests without the repo runner."""
    commands = native_commands(root, matrix)
    if not commands:
        return
    for command in commands:
        subprocess.run(command, cwd=root, check=True)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "operation",
        choices=(
            "plan",
            "quick-plan",
            "native-plan",
            "android-plan",
            "ios-plan",
            "run",
            "quick",
            "native",
        ),
    )
    parser.add_argument("--kind", choices=("rust", "go", "node", "kotlin", "python"))
    parser.add_argument("--event", default="")
    parser.add_argument("--action", default="")
    parser.add_argument("--label", default="")
    parser.add_argument("--suite", default="")
    parser.add_argument("--base", default="")
    parser.add_argument("--head", default="HEAD")
    parser.add_argument("--projects", default="[]")
    parser.add_argument("--matrix", default='{"include": []}')
    args = parser.parse_args()
    root = Path(__file__).resolve().parents[4]
    if args.operation == "quick-plan":
        if not args.kind:
            parser.error("quick-plan requires --kind")
        groups = plan(root, changed_paths(root, args.base, args.head))["include"]
        projects = next((g["projects"] for g in groups if g["kind"] == args.kind), [])
        print("selected=" + str(bool(projects)).lower())
        print("projects=" + json.dumps(projects))
    elif args.operation == "android-plan":
        paths = (
            changed_paths(root, args.base, args.head)
            if args.event in ("pull_request", "merge_group")
            else []
        )
        build = android_device_changes(root, args.event, args.action, args.label, paths)
        print("build=" + str(build).lower())
    elif args.operation == "ios-plan":
        paths = (
            changed_paths(root, args.base, args.head)
            if args.event in ("pull_request", "merge_group")
            else []
        )
        build, bindings, integration = ios_changes(
            root, args.event, args.action, args.label, args.suite, paths
        )
        light = ios_light(args.event, args.action, args.label)
        release_scan = ios_release_scan_selected(paths) if light else True
        matrix = (
            ios_matrix(args.suite, light=light, release_scan=release_scan)
            if build
            else {"include": []}
        )
        print("build=" + str(build).lower())
        print("bindings=" + str(bindings).lower())
        print("integration=" + str(integration).lower())
        print("matrix=" + json.dumps(matrix, separators=(",", ":")))
    elif args.operation in ("plan", "native-plan"):
        planner = plan if args.operation == "plan" else native_plan
        print(json.dumps(planner(root, changed_paths(root, args.base, args.head))))
    elif args.operation == "run":
        run_projects(root, json.loads(args.projects))
    elif args.operation == "quick":
        run_quick(root, json.loads(args.projects))
    else:
        run_native(root, json.loads(args.matrix))


if __name__ == "__main__":
    main()
