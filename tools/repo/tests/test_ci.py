"""Affected selection must never schedule unrelated project bodies."""

import fnmatch
import json
import re
import subprocess
import sys
from pathlib import Path
from types import SimpleNamespace

import pytest

from repo import ci

ROOT = Path(__file__).resolve().parents[3]


@pytest.mark.parametrize(
    ("paths", "expected"),
    [
        ([], set()),
        (["docs/testing.md", "README.md", ".local-docs/acceptance/result"], set()),
        (["apps/ios/WhaleRein/App/WhaleReinApp.swift"], set()),
        (["tools/ios-stack/ios_stack.py"], set()),
        (["crates/core/src/api.rs"], {"core", "cli"}),
        (["apps/cli/src/main.rs"], {"cli"}),
        (
            ["crates/crypto/src/lib.rs"],
            {
                "crypto",
                "core",
                "cli",
                "hub",
                "hub-codex",
                "hub-dsh",
                "hub-app",
            },
        ),
        (
            ["host/plugins/dsh-app-server/src/transport.js"],
            {"dsh-app-server", "hub-dsh", "hub-app"},
        ),
        (
            ["host/plugins/dsh-app-server/native/src/lib.rs"],
            {"dsh-app-server-pipe", "dsh-app-server", "hub-dsh", "hub-app"},
        ),
        (["host/adapters/dsh/src/connection.rs"], {"hub-dsh", "hub-app"}),
        (
            ["host/adapters/jsonrpc/src/lib.rs"],
            {"adapter-jsonrpc", "hub-codex", "hub-dsh", "hub-app"},
        ),
        (["services/access/internal/config/config.go"], {"access"}),
        (["go.sum"], {"access"}),
        (
            ["contracts/client-environment/catalog.json"],
            {"core", "cli"},
        ),
        (
            ["Cargo.lock"],
            {
                "adapter-jsonrpc",
                "dsh-app-server-pipe",
                "crypto",
                "core",
                "cli",
                "endpoint",
                "proto",
                "hub",
                "hub-codex",
                "hub-dsh",
                "hub-app",
                "cloud-account",
                "stream-markdown",
                "stream-markdown-math",
            },
        ),
        (
            ["pnpm-lock.yaml"],
            {"dsh-app-server", "hub-dsh", "hub-app", "hub-ui", "ui"},
        ),
        (["apps/android/state/src/test/kotlin/SampleTest.kt"], {"android-state"}),
        (["apps/android/gradle/libs.versions.toml"], {"android-state"}),
        # Application and bridge changes belong to the explicit Android device
        # workflow; they must not schedule the JDK-only project.
        (["apps/android/app/build.gradle.kts"], set()),
        (["apps/android/core-bridge/build.gradle.kts"], set()),
    ],
)
def test_plan_selects_only_affected_consumers(paths, expected):
    matrix = ci.plan(ROOT, paths)
    assert {p for job in matrix["include"] for p in job["projects"]} == expected


@pytest.mark.parametrize(
    "path",
    [
        "apps/android/core-bridge/src/androidTest/kotlin/NativeBridgeDeviceTest.kt",
        "crates/core/src/api.rs",
        "crates/crypto/src/lib.rs",
        "proto/v1/whalerein.proto",
        "tools/repo/src/repo/runners/android.py",
        ".github/workflows/full-ci.yml",
    ],
)
def test_android_device_filter_tracks_shared_native_inputs(path):
    assert ci.android_device_selected(ROOT, [path])


@pytest.mark.parametrize(
    "path",
    [
        "docs/testing.md",
        "apps/ios/WhaleRein/App/WhaleReinApp.swift",
        "host/plugins/dsh-app-server/src/sessions.js",
    ],
)
def test_android_device_filter_ignores_unrelated_inputs(path):
    assert not ci.android_device_selected(ROOT, [path])


@pytest.mark.parametrize(
    ("event", "action", "label", "paths", "expected"),
    [
        ("pull_request", "synchronize", "run-full-ci", ["crates/core/src/api.rs"], False),
        ("pull_request", "labeled", "other", ["crates/core/src/api.rs"], False),
        ("pull_request", "labeled", "run-full-ci", ["apps/android/app/build.gradle.kts"], True),
        ("pull_request", "labeled", "run-full-ci", ["crates/core/src/api.rs"], True),
        ("pull_request", "labeled", "run-full-ci", ["proto/v1/whalerein.proto"], True),
        ("pull_request", "labeled", "run-full-ci", ["docs/testing.md"], False),
        ("merge_group", "", "", ["proto/v1/whalerein.proto"], True),
        ("workflow_dispatch", "", "", [], True),
        ("schedule", "", "", [], True),
        ("push", "", "", [], True),
    ],
)
def test_android_device_policy_respects_labels_and_push_tiers(
    event, action, label, paths, expected
):
    assert ci.android_device_changes(ROOT, event, action, label, paths) is expected


@pytest.mark.parametrize(
    "path",
    [
        "apps/ios/WhaleRein/App/WhaleReinApp.swift",
        "tools/repo/src/repo/testing.py",
        "repo",
        ".github/workflows/ios.yml",
        ".github/actions/select-ios-simulator/action.yml",
    ],
)
def test_ios_filter_runs_the_unit_plan_for_app_owned_inputs(path):
    assert ci.ios_build_selected(ROOT, [path])
    assert not ci.ios_bindings_selected(ROOT, [path])


@pytest.mark.parametrize(
    "path",
    [
        "contracts/client-environment/catalog.json",
        "crates/cloud-account/src/secrets.rs",
        "crates/core/src/api.rs",
        "crates/crypto/src/lib.rs",
        "crates/stream-markdown-core/src/lib.rs",
        "crates/stream-markdown-math/src/lib.rs",
        "proto/v1/whalerein.proto",
        "Cargo.toml",
        "Cargo.lock",
        "rust-toolchain.toml",
    ],
)
def test_ios_filter_rebuilds_bindings_for_shared_inputs(path):
    assert ci.ios_bindings_selected(ROOT, [path])
    assert not ci.ios_build_selected(ROOT, [path])


@pytest.mark.parametrize(
    "path", ["docs/testing.md", "apps/android/app/build.gradle.kts", "host/hub/src/router.rs"]
)
def test_ios_build_filter_ignores_unrelated_inputs(path):
    assert not ci.ios_build_selected(ROOT, [path])
    assert not ci.ios_bindings_selected(ROOT, [path])


def test_ios_workflow_push_paths_cover_every_ios_build_input():
    """Push triggers must not drop a path the iOS planner would select."""
    workflow = (ROOT / ".github/workflows/ios.yml").read_text(encoding="utf-8")
    push = workflow.split("  push:\n", 1)[1].split("  schedule:", 1)[0]
    patterns = re.findall(r'^\s+- "([^"]+)"$', push, re.MULTILINE)
    assert patterns, "ios.yml push paths not found"
    inputs = (
        *ci.IOS_APP_INPUTS,
        *ci.IOS_BINDING_INPUTS,
        *ci._mobile_project_inputs(ROOT),
    )
    for entry in inputs:
        sample = entry + "sample" if entry.endswith("/") else entry
        assert any(fnmatch.fnmatchcase(sample, pattern) for pattern in patterns), entry


def test_ios_bindings_job_pins_the_primary_lane():
    """The bindings job must not drift from the matrix's image/Xcode pin."""
    workflow = (ROOT / ".github/workflows/ios.yml").read_text(encoding="utf-8")
    job = workflow.split("\n  bindings:\n", 1)[1].split("\n  integration:\n", 1)[0]
    assert f"runs-on: {ci.IOS_PRIMARY['runner']}" in job
    assert f'XCODE_VERSION: "{ci.IOS_PRIMARY["xcode"]}"' in job
    assert f"/Applications/Xcode_{ci.IOS_PRIMARY['xcode']}.app" in job


def test_ios_binding_fingerprint_inputs_are_selected_by_the_planner():
    """Every tracked XCFramework input must invalidate or select the iOS build."""
    from repo.runners import ios

    text = (ROOT / "apps/ios/scripts/prepare-bindings.py").read_text(encoding="utf-8")
    block = text.split("INPUTS = (", 1)[1].split(")", 1)[0]
    entries = re.findall(r'"([^"]+)"', block)
    assert tuple(entries) == ios.BINDING_INPUTS
    assert "crates/cloud-account" in entries
    assert "contracts/client-environment/catalog.json" in entries
    for entry in entries:
        location = ROOT / entry
        if not location.exists():
            continue
        sample = f"{entry}/sample" if location.is_dir() else entry
        assert ci.ios_build_selected(ROOT, [sample]) or ci.ios_bindings_selected(ROOT, [sample]), (
            entry
        )
    printed = subprocess.check_output(
        [sys.executable, str(ROOT / "apps/ios/scripts/prepare-bindings.py"), "--print-inputs-hash"],
        text=True,
    ).strip()
    assert printed == ios._binding_fingerprint(ROOT)


def test_node_packages_measure_browser_coverage_when_src_runs_in_chromium():
    """Node's own coverage cannot see components that only execute in the browser."""
    from repo.projects import load_projects

    projects = {project.id: project for project in load_projects(ROOT)}
    assert projects["ui"].coverage_source == "browser"
    assert projects["hub-ui"].coverage_source == "browser"
    assert projects["dsh-app-server"].coverage_source == ""


def test_ios_matrix_selects_the_requested_suite():
    assert [job["target"] for job in ci.ios_matrix("unit")["include"]] == ["ios-unit"]
    assert [job["target"] for job in ci.ios_matrix("smoke")["include"]] == [
        "ios-unit",
        "ios-ui-smoke",
    ]
    full = ci.ios_matrix("full")["include"]
    assert [job["target"] for job in full] == [
        "ios-unit",
        "ios-unit",
        "ios-ui",
        "ios-ui",
        "ios-ui",
        "ios-ui",
    ]
    assert ci.ios_matrix("integration") == {"include": []}
    assert [job["target"] for job in ci.ios_matrix(light=True)["include"]] == ["ios-unit"]
    assert [job["target"] for job in ci.ios_matrix("full", light=True)["include"]] == ["ios-unit"]


def test_ios_matrix_pins_one_image_xcode_and_runtime_per_lane():
    """A job must never inherit a runner that lacks its Xcode or simulator."""
    lanes = {
        (job["runner"], job["xcode"], job["ios_major"])
        for suite, light in (
            ("unit", False),
            ("smoke", False),
            ("full", False),
            ("full", True),
            ("", True),
        )
        for job in ci.ios_matrix(suite, light=light)["include"]
    }
    assert lanes == {("xcode-27", "27.2", "27"), ("macos-15", "16.4", "18")}
    # The newest Xcode and the deployment baseline never share a lane.
    for job in ci.ios_matrix("full")["include"]:
        assert job["name"] != "unit-ios18" or job["runner"] == "macos-15"
        assert job["name"] == "unit-ios18" or job["runner"] == "xcode-27"
    assert ci.ios_changes(ROOT, "schedule", "", "", "", []) == (True, False, True)
    assert ci.ios_changes(ROOT, "workflow_dispatch", "", "", "integration", []) == (
        False,
        False,
        True,
    )
    assert ci.ios_changes(ROOT, "workflow_dispatch", "", "", "full", []) == (True, False, False)
    assert ci.ios_changes(ROOT, "workflow_dispatch", "", "", "unit", []) == (True, False, False)
    assert ci.ios_changes(ROOT, "pull_request", "synchronize", "run-full-ci", "full", []) == (
        False,
        False,
        False,
    )
    assert ci.ios_changes(
        ROOT, "pull_request", "labeled", "run-full-ci", "full", ["crates/core/src/api.rs"]
    ) == (
        True,
        False,
        False,
    )


def test_ios_pull_requests_split_the_app_plan_from_the_bindings_build():
    """Only app-owned inputs can introduce a Release-only Swift break."""
    app_path = "apps/ios/WhaleRein/App/WhaleReinApp.swift"
    assert ci.ios_light("pull_request", "synchronize", "") is True
    assert ci.ios_light("pull_request", "labeled", "run-full-ci") is False
    assert ci.ios_light("push", "", "") is False
    assert ci.ios_changes(ROOT, "pull_request", "synchronize", "", "", [app_path]) == (
        True,
        False,
        False,
    )
    assert ci.ios_changes(ROOT, "pull_request", "opened", "", "", ["apps/ios/README.md"]) == (
        False,
        False,
        False,
    )
    assert ci.ios_release_scan_selected(["apps/ios/WhaleReinTests/AppRuntimeTests.swift"]) is False
    assert ci.ios_release_scan_selected([app_path]) is True
    assert ci.ios_release_scan_selected([]) is True
    assert ci.ios_changes(
        ROOT, "pull_request", "synchronize", "", "", ["crates/core/src/api.rs"]
    ) == (
        False,
        True,
        False,
    )
    assert ci.ios_changes(ROOT, "pull_request", "synchronize", "", "", ["docs/testing.md"]) == (
        False,
        False,
        False,
    )


def test_ios_plan_pins_the_release_scan_gate_in_the_emitted_matrix(monkeypatch, capsys):
    """The workflow gates Release-only verification on matrix.release_scan.

    A test-only PR skips the scan, while an app PR and every full matrix keep
    it. Pin the emitted matrix key, not only the selector helper, because
    .github/workflows/ios.yml reads matrix.release_scan and treats a missing
    key as false, which would silently disable both Release-only steps.
    """
    for paths, expected in [
        (["apps/ios/WhaleReinTests/AppRuntimeTests.swift"], False),
        (["apps/ios/WhaleRein/App/WhaleReinApp.swift"], True),
    ]:
        monkeypatch.setattr(ci, "changed_paths", lambda *args, _paths=paths: _paths)
        monkeypatch.setattr(
            sys,
            "argv",
            [
                "ci",
                "ios-plan",
                "--event",
                "pull_request",
                "--action",
                "synchronize",
                "--base",
                "base",
                "--head",
                "head",
            ],
        )
        ci.main()
        output = capsys.readouterr().out.splitlines()
        assert output[:3] == ["build=true", "bindings=false", "integration=false"], output
        matrix = json.loads(output[3].removeprefix("matrix="))
        assert len(matrix["include"]) == 1, matrix
        unit = matrix["include"][0]
        assert unit["target"] == "ios-unit" and unit["release_scan"] is expected, (paths, unit)

    for suite in ("", "unit", "smoke", "full"):
        for job in ci.ios_matrix(suite)["include"]:
            if job["name"] == "unit":
                assert job["release_scan"] is True, (suite, job)


def test_unknown_events_do_not_request_heavy_work():
    assert ci.android_device_changes(ROOT, "unknown", "", "", ["crates/core/src/api.rs"]) is False
    assert ci.ios_changes(ROOT, "unknown", "", "", "", ["crates/core/src/api.rs"]) == (
        False,
        False,
        False,
    )


def test_cli_android_and_ios_plan_outputs(monkeypatch, capsys):
    monkeypatch.setattr(ci, "changed_paths", lambda *args: ["crates/core/src/api.rs"])
    monkeypatch.setattr(
        sys,
        "argv",
        [
            "ci",
            "android-plan",
            "--event",
            "pull_request",
            "--action",
            "labeled",
            "--label",
            "run-full-ci",
        ],
    )
    ci.main()
    assert capsys.readouterr().out == "build=true\n"
    monkeypatch.setattr(
        sys,
        "argv",
        [
            "ci",
            "ios-plan",
            "--event",
            "pull_request",
            "--action",
            "labeled",
            "--label",
            "run-full-ci",
            "--suite",
            "unit",
        ],
    )
    ci.main()
    output = capsys.readouterr().out.splitlines()
    assert output[:3] == ["build=true", "bindings=false", "integration=false"]
    assert json.loads(output[3].removeprefix("matrix="))["include"][0]["target"] == "ios-unit"
    monkeypatch.setattr(
        sys,
        "argv",
        [
            "ci",
            "ios-plan",
            "--event",
            "pull_request",
            "--action",
            "synchronize",
            "--base",
            "base",
            "--head",
            "head",
        ],
    )
    ci.main()
    output = capsys.readouterr().out.splitlines()
    # An ordinary PR that only touches shared inputs rebuilds the bindings and
    # leaves the app plan to the full matrix.
    assert output[:3] == ["build=false", "bindings=true", "integration=false"]
    assert json.loads(output[3].removeprefix("matrix=")) == {"include": []}


def test_shared_inputs_do_not_schedule_android_state():
    for path in (
        "proto/v1/whalerein.proto",
        "tools/repo/src/repo/testing.py",
        ".github/workflows/ci.yml",
        "Cargo.lock",
        "new-build-config",
    ):
        matrix = ci.plan(ROOT, [path])
        selected = {p for job in matrix["include"] for p in job["projects"]}
        assert "android-state" not in selected, path


@pytest.mark.parametrize(
    "path",
    [
        "proto/v1/whalerein.proto",
        "tests/fixtures/proto/fields.json",
        "tools/repo/src/repo/testing.py",
        ".github/workflows/ci.yml",
        "tests/integration/cases/test_chain.py",
        "tests/e2e/attachment-cos/stack.sh",
        "deploy/docker/access.Dockerfile",
        "new-build-config",
    ],
)
def test_shared_and_unknown_inputs_select_every_project(path):
    matrix = ci.plan(ROOT, [path])
    assert {project for job in matrix["include"] for project in job["projects"]} == {
        "access",
        "adapter-jsonrpc",
        "cli",
        "cloud-account",
        "core",
        "crypto",
        "dsh-app-server",
        "dsh-app-server-pipe",
        "endpoint",
        "hub",
        "hub-app",
        "hub-codex",
        "hub-dsh",
        "hub-ui",
        "proto",
        "repo",
        "stream-markdown",
        "stream-markdown-math",
        "ui",
    }


def test_diff_preserves_deleted_and_renamed_paths(monkeypatch):
    calls = []

    def run(command, **kwargs):
        calls.append(command)
        return SimpleNamespace(stdout=b"crates/core/old.rs\0apps/cli/new.rs\0")

    monkeypatch.setattr(ci.subprocess, "run", run)
    assert ci.changed_paths(ROOT, "base", "head") == ["crates/core/old.rs", "apps/cli/new.rs"]
    assert "--no-renames" in calls[0]
    monkeypatch.setattr(ci.subprocess, "run", lambda *a, **k: SimpleNamespace(stdout=b""))
    assert ci.changed_paths(ROOT, "base", "head") == []
    assert ci.changed_paths(ROOT, "", "head") == [".github/workflows/ci.yml"]
    assert ci.changed_paths(ROOT, "0000", "head") == [".github/workflows/ci.yml"]


def test_execution_excludes_unselected_projects_and_unsupported_build(monkeypatch):
    calls = []
    monkeypatch.setattr(ci.subprocess, "run", lambda cmd, **kwargs: calls.append(cmd))
    ci.run_projects(ROOT, ["dsh-app-server"])
    assert calls == [
        [sys.executable, "-m", "repo", "check", "dsh-app-server"],
        [sys.executable, "-m", "repo", "test", "dsh-app-server", "--coverage"],
    ]
    calls.clear()
    ci.run_projects(ROOT, ["cli"])
    assert [cmd[3] for cmd in calls] == ["check", "build", "test"]
    calls.clear()
    ci.run_projects(ROOT, ["android-state"])
    assert calls == [
        [sys.executable, "-m", "repo", "check", "android-state"],
        [sys.executable, "-m", "repo", "test", "android-state", "--coverage"],
    ]
    with pytest.raises(ValueError, match="explicit"):
        ci.run_projects(ROOT, [])


def test_cli_plan_and_run(monkeypatch, capsys):
    monkeypatch.setattr("sys.argv", ["ci", "plan", "--base", "base"])
    monkeypatch.setattr(ci, "changed_paths", lambda *args: ["apps/cli/src/main.rs"])
    ci.main()
    assert json.loads(capsys.readouterr().out)["include"][0]["projects"] == ["cli"]
    calls = []
    monkeypatch.setattr("sys.argv", ["ci", "run", "--projects", '["cli"]'])
    monkeypatch.setattr(ci, "run_projects", lambda *args: calls.append(args[1]))
    ci.main()
    assert calls == [["cli"]]


def test_native_commands_follow_the_affected_selection():
    matrix = ci.plan(ROOT, ["crates/core/src/api.rs", "services/access/internal/config/config.go"])
    commands = ci.native_commands(ROOT, matrix)
    assert ["cargo", "test", "--package", "whalerein-core"] in commands
    assert ["cargo", "test", "--package", "whalerein-cli"] in commands
    assert [
        "go",
        "test",
        "./services/access/...",
        "./proto/v1/bindings/go/...",
    ] in commands


def test_native_commands_cover_node_and_python_projects():
    node = ci.plan(ROOT, ["host/plugins/dsh-app-server/src/transport.js"])
    assert ci.native_commands(ROOT, node) == [
        ["pnpm", "--filter", "@whalerein/dsh-app-server", "test"],
        ["cargo", "test", "--package", "whalerein-hub-dsh"],
        ["cargo", "test", "--package", "whalerein-hub-app"],
    ]
    python = ci.plan(ROOT, ["tools/repo/src/repo/testing.py"])
    assert [
        "uv",
        "run",
        "--project",
        "tools/repo",
        "pytest",
        "tools/repo/tests",
    ] in ci.native_commands(ROOT, python)


def test_native_runs_selected_commands_without_coverage(monkeypatch):
    calls = []
    monkeypatch.setattr(ci.subprocess, "run", lambda cmd, **kwargs: calls.append((cmd, kwargs)))
    ci.run_native(ROOT, {"include": [{"kind": "rust", "projects": ["cli"]}]})
    assert calls == [
        (["cargo", "test", "--package", "whalerein-cli"], {"cwd": ROOT, "check": True})
    ]
    assert all("--coverage" not in command for command, _ in calls)
    calls.clear()
    ci.run_native(ROOT, {"include": []})
    assert calls == []


def test_cli_native_passes_the_selected_matrix(monkeypatch):
    calls = []
    monkeypatch.setattr(
        "sys.argv",
        ["ci", "native", "--matrix", '{"include": [{"kind": "go", "projects": ["access"]}]}'],
    )
    monkeypatch.setattr(ci, "run_native", lambda root, matrix: calls.append(matrix))
    ci.main()
    assert calls == [{"include": [{"kind": "go", "projects": ["access"]}]}]


def test_native_plan_schedules_matching_rust_consumers_on_both_systems():
    jobs = ci.native_plan(ROOT, ["crates/core/src/api.rs"])["include"]
    assert {job["os"] for job in jobs} == {"macos-26", "windows-2025"}
    assert all(set(job["projects"]) == {"core", "cli"} for job in jobs)
    assert ci.native_plan(ROOT, ["ui/src/index.ts"]) == {"include": []}
    assert ci.native_plan(ROOT, ["docs/testing.md"]) == {"include": []}
    assert all(
        "proto" in job["projects"]
        for job in ci.native_plan(ROOT, [".github/workflows/ci.yml"])["include"]
    )


def test_native_plan_leaves_windows_pipe_to_the_dedicated_workflow():
    jobs = ci.native_plan(ROOT, ["host/plugins/dsh-app-server/native/src/lib.rs"])["include"]
    by_os = {job["os"]: set(job["projects"]) for job in jobs}
    assert by_os == {
        "macos-26": {"dsh-app-server-pipe", "hub-dsh", "hub-app"},
        "windows-2025": {"hub-dsh", "hub-app"},
    }


def test_quick_checks_never_compile_rust_or_collect_coverage(monkeypatch):
    calls = []
    monkeypatch.setattr(ci.subprocess, "run", lambda cmd, **kwargs: calls.append(cmd))
    ci.run_quick(ROOT, ["core", "cli", "dsh-app-server"])
    rust = [cmd for cmd in calls if cmd[0] == "cargo"]
    assert len(rust) == 2
    assert all(cmd[1] == "fmt" and cmd[-2:] == ["--", "--check"] for cmd in rust)
    assert [cmd[3] for cmd in calls if cmd[0] == sys.executable] == ["check", "test"]
    assert all("--coverage" not in cmd for cmd in calls)
    with pytest.raises(ValueError, match="explicit"):
        ci.run_quick(ROOT, [])


def test_quick_failure_stops_subsequent_checks(monkeypatch):
    import subprocess

    calls = []

    def fail(cmd, **kwargs):
        calls.append(cmd)
        raise subprocess.CalledProcessError(1, cmd)

    monkeypatch.setattr(ci.subprocess, "run", fail)
    with pytest.raises(subprocess.CalledProcessError):
        ci.run_quick(ROOT, ["core", "dsh-app-server"])
    assert len(calls) == 1


@pytest.mark.parametrize("kind,selected", [("rust", "true"), ("node", "false")])
def test_quick_plan_emits_single_line_outputs(monkeypatch, capsys, kind, selected):
    monkeypatch.setattr("sys.argv", ["ci", "quick-plan", "--kind", kind])
    monkeypatch.setattr(ci, "changed_paths", lambda *args: ["apps/cli/src/main.rs"])
    ci.main()
    lines = capsys.readouterr().out.splitlines()
    assert lines[0] == "selected=" + selected
    assert json.loads(lines[1].removeprefix("projects=")) == (["cli"] if kind == "rust" else [])


def test_quick_plan_requires_kind(monkeypatch):
    monkeypatch.setattr("sys.argv", ["ci", "quick-plan"])
    with pytest.raises(SystemExit) as error:
        ci.main()
    assert error.value.code == 2


def test_quick_cli_dispatch(monkeypatch):
    calls = []
    monkeypatch.setattr("sys.argv", ["ci", "quick", "--projects", '["cli"]'])
    monkeypatch.setattr(ci, "run_quick", lambda root, projects: calls.append(projects))
    ci.main()
    assert calls == [["cli"]]


def test_full_ci_reports_every_selected_target_at_the_failing_stage(monkeypatch):
    calls = []

    def fail_core_check(command, **kwargs):
        calls.append(command[3:])
        if command[3:] == ["check", "core"]:
            raise ci.subprocess.CalledProcessError(1, command)

    monkeypatch.setattr(ci.subprocess, "run", fail_core_check)
    with pytest.raises(ci.subprocess.CalledProcessError):
        ci.run_projects(ROOT, ["core", "proto"])
    assert calls == [["check", "core"], ["check", "proto-rust"]]
