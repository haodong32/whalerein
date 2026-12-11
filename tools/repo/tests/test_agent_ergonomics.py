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
