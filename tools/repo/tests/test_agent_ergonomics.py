"""Tests for terminal failure summaries and Android Studio JBR discovery."""

from io import StringIO

from repo.progress import Display
from repo.pytest_report import _failure_summary
from repo.runners import kotlin


def test_failure_summary_prefers_pytest_error_lines():
    diagnostics = [
        {
            "phase": "call",
            "message": (
                "def test_demo():\n"
                ">       assert 1 == 2\n"
                "E       AssertionError: assert 1 == 2\n"
                "E       +  where 1 = left()\n"
            ),
        }
    ]
    phase, summary = _failure_summary(diagnostics)
    assert phase == "call"
    assert summary.splitlines() == [
        "E       AssertionError: assert 1 == 2",
        "E       +  where 1 = left()",
    ]


def test_failure_summary_falls_back_to_tail_lines_and_handles_empty():
    assert _failure_summary([]) == ("test", "")
    phase, summary = _failure_summary([{"phase": "setup", "message": "line 1\nline 2\nboom\n"}])
    assert phase == "setup"
    assert summary == "line 1\nline 2\nboom"


def test_progress_display_prints_inline_failure_reason():
    buffer = StringIO()
    display = Display(stream=buffer)
    display.event(
        {
            "event": "finish",
            "id": "tests/test_demo.py::test_fail",
            "description": "demo fail",
            "status": "failed",
            "phase": "call",
            "reason": "E assert 1 == 2\nE extra detail",
        }
    )
    output = buffer.getvalue()
    assert "Reason E assert 1 == 2" in output
    assert "E extra detail" in output
    assert "see report diagnostics" not in output


def test_progress_display_falls_back_when_reason_is_missing():
    buffer = StringIO()
    display = Display(stream=buffer)
    display.event(
        {
            "event": "finish",
            "id": "tests/test_demo.py::test_fail",
            "description": "demo fail",
            "status": "failed",
        }
    )
    assert "see report diagnostics" in buffer.getvalue()


def test_gradle_env_respects_existing_java_home(tmp_path):
    assert kotlin.gradle_env({"JAVA_HOME": str(tmp_path)}) is None


def test_gradle_env_returns_none_off_macos(monkeypatch):
    monkeypatch.setattr(kotlin.sys, "platform", "linux")
    assert kotlin.gradle_env({}) is None


def test_gradle_env_discovers_user_android_studio_jbr(monkeypatch, tmp_path):
    jbr_java = tmp_path / "Applications/Android Studio.app/Contents/jbr/Contents/Home/bin/java"
    jbr_java.parent.mkdir(parents=True)
    jbr_java.write_text("#!/bin/sh\n")
    monkeypatch.setattr(kotlin.sys, "platform", "darwin")
    monkeypatch.setattr(kotlin.Path, "home", staticmethod(lambda: tmp_path))
    # Force system /Applications check to miss when running on a Mac with Android Studio installed.
    original_is_file = kotlin.Path.is_file

    def fake_is_file(self):
        if str(self).startswith("/Applications/"):
            return False
        return original_is_file(self)

    monkeypatch.setattr(kotlin.Path, "is_file", fake_is_file)
    assert kotlin.gradle_env({}) == {"JAVA_HOME": str(jbr_java.parent.parent)}


def test_ios_fast_builds_incremental_xcodebuild_command(monkeypatch, tmp_path):
    import json
    from types import SimpleNamespace

    from repo.runners import ios

    (tmp_path / "apps/ios/WhaleRein.xcodeproj").mkdir(parents=True)
    calls = []

    class FakeOut:
        def info(self, msg):
            pass

        def error(self, msg):
            pass

    class FakeRunner:
        out = FakeOut()

        def __init__(self, output="Test run with 1 tests in 1 suite passed"):
            self.output = output

        def require(self, tool):
            pass

        def run(self, argv, cwd, **kwargs):
            calls.append(argv)
            if argv[0] == "xcrun":
                payload = {
                    "devices": {
                        "iOS": [
                            {
                                "udid": "6335D414-21EA-42C2-B01A-6CD8EFD0B32F",
                                "name": "iPhone 16",
                                "state": "Booted",
                                "isAvailable": True,
                            }
                        ]
                    }
                }
                return SimpleNamespace(ok=True, stdout=json.dumps(payload), tail=lambda: "")
            return SimpleNamespace(
                ok=True,
                stdout="",
                stderr="",
                output=self.output,
                tail=lambda: "",
            )

    monkeypatch.setattr(ios.sys, "platform", "darwin")
    data, code = ios.run_ios_fast(FakeRunner(), tmp_path, case_filter="AppStateBridgeTests")
    assert code == 0
    assert data["fast"] is True
    assert data["ok"] is True
    assert calls[1][0:2] == ["xcodebuild", "test"]
    assert "-only-testing:WhaleReinTests/AppStateBridgeTests" in calls[1]
    # Simulator builds must keep their ad-hoc signature: iOS 27 rejects
    # unsigned apps that access the Keychain with errSecMissingEntitlement.
    assert "CODE_SIGNING_ALLOWED=NO" not in calls[1]

    data, code = ios.run_ios_fast(
        FakeRunner(output="Executed 0 tests, with 0 failures (0 unexpected) in 0.000 seconds"),
        tmp_path,
        case_filter="DefinitelyNoSuchFastTest",
    )
    assert code == 2
    assert data["ok"] is False
    assert data["error"] == "unmatched-case-filter"


def test_unit_runner_executes_distinct_languages_in_parallel_with_opt_in(
    monkeypatch, tmp_path, out
):
    monkeypatch.setenv("WHALEREIN_PARALLEL_UNIT_LANES", "1")
    import threading
    from types import SimpleNamespace

    from repo import testing
    from repo.projects import Project

    barrier = threading.Barrier(2, timeout=2.0)
    active_rust = 0
    max_rust = 0
    lock = threading.Lock()

    def make_collector(kind):
        def collect(project, runner, execute, only=None, **options):
            nonlocal active_rust, max_rust
            if kind == "rust":
                with lock:
                    active_rust += 1
                    max_rust = max(max_rust, active_rust)
                if project.id == "r1":
                    barrier.wait()
                with lock:
                    active_rust -= 1
            else:
                barrier.wait()
            return {
                "completeness": "complete",
                "exit_code": 0,
                "tests": [{"id": "case", "status": "passed"}],
            }

        return SimpleNamespace(collect=collect)

    monkeypatch.setitem(testing.RUNNERS, "rust", make_collector("rust"))
    monkeypatch.setitem(testing.RUNNERS, "go", make_collector("go"))

    projects = [
        Project("r1", "rust", tmp_path, tmp_path / "Cargo.toml", tmp_path, "r1"),
        Project("g1", "go", tmp_path, tmp_path / "go.mod", tmp_path, "g1"),
        Project("r2", "rust", tmp_path, tmp_path / "Cargo.toml", tmp_path, "r2"),
    ]
    data, code = testing.run(
        tmp_path,
        projects,
        SimpleNamespace(out=out),
        testing.TestRequest(suite="unit", projects=("r1", "g1", "r2")),
    )
    import json
    from pathlib import Path

    assert code == 0
    assert max_rust == 1
    report = json.loads(Path(data["json"]).read_text())
    assert [scope["project"] for scope in report["scopes"]] == ["r1", "g1", "r2"]


def test_unit_runner_serializes_languages_by_default(monkeypatch, tmp_path, out):
    import threading
    import time
    from types import SimpleNamespace

    from repo import testing
    from repo.projects import Project

    monkeypatch.delenv("WHALEREIN_PARALLEL_UNIT_LANES", raising=False)
    active = 0
    peak = 0
    order = []
    lock = threading.Lock()

    def make_collector(kind):
        def collect(project, runner, execute, only=None, **options):
            nonlocal active, peak
            with lock:
                active += 1
                peak = max(peak, active)
                order.append((kind, project.id))
            time.sleep(0.05)
            with lock:
                active -= 1
            return {
                "completeness": "complete",
                "exit_code": 0,
                "tests": [{"id": "case", "status": "passed"}],
            }

        return SimpleNamespace(collect=collect)

    monkeypatch.setitem(testing.RUNNERS, "rust", make_collector("rust"))
    monkeypatch.setitem(testing.RUNNERS, "go", make_collector("go"))

    projects = [
        Project("r1", "rust", tmp_path, tmp_path / "Cargo.toml", tmp_path, "r1"),
        Project("g1", "go", tmp_path, tmp_path / "go.mod", tmp_path, "g1"),
    ]
    data, code = testing.run(
        tmp_path,
        projects,
        SimpleNamespace(out=out),
        testing.TestRequest(suite="unit", projects=("r1", "g1")),
    )
    assert code == 0
    assert peak == 1
    assert [entry[1] for entry in order] == ["r1", "g1"]


def test_integration_auto_parallel_defaults_for_large_targets(monkeypatch):
    from repo.runners import integration
    from repo.testing import TestRequest

    monkeypatch.setattr(integration.os, "cpu_count", lambda: 8)
    assert integration._effective_parallel("integration", TestRequest(suite="integration")) == 4
    assert integration._effective_parallel("chain", TestRequest(suite="integration")) == 4
    assert integration._effective_parallel("native-dsh", TestRequest(suite="integration")) == 4
    assert integration._effective_parallel("protocol", TestRequest(suite="integration")) == 1
    assert (
        integration._effective_parallel("integration", TestRequest(suite="integration", only="foo"))
        == 1
    )
    assert (
        integration._effective_parallel("integration", TestRequest(suite="integration", parallel=2))
        == 2
    )
