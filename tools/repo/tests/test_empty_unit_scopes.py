"""An unfiltered unit scope that discovers nothing must not report success."""

from __future__ import annotations

import shutil
from pathlib import Path

import pytest

from repo import testing
from repo.output import Output
from repo.process import Runner
from repo.projects import Project
from repo.reports.model import read_report


def _project(path: Path, project_id: str, kind: str, manifest: str) -> Project:
    return Project(project_id, kind, path, path / manifest, path, id=project_id)


def _run(project: Project, root: Path, request: testing.TestRequest):
    runner = Runner(Output(quiet=True))
    data, code = testing.run(
        root,
        [project],
        runner,
        request,
        root / "run",
    )
    return data, code, read_report(Path(data["json"]))


def test_unfiltered_go_module_without_test_files_is_not_a_complete_pass(tmp_path):
    if not shutil.which("go"):
        pytest.skip("Go unavailable")
    (tmp_path / "go.mod").write_text("module test.local/empty\n\ngo 1.23\n")
    (tmp_path / "empty.go").write_text("package empty\n\nfunc Value() int { return 1 }\n")
    project = _project(tmp_path, "empty", "go", "go.mod")
    data, code, report = _run(project, tmp_path, testing.TestRequest(projects=("empty",)))
    assert code != 0, "an unfiltered Go scope with no cases must not exit successfully"
    assert report["completeness"] == "incomplete"
    scope = report["scopes"][0]
    assert scope["tests"] == []
    assert scope["errors"] == [
        "No test cases discovered; an unfiltered unit scope must observe at least one case"
    ]
    assert report["summary"]["cases"] == 0


def test_unfiltered_rust_crate_without_tests_is_not_a_complete_pass(tmp_path):
    if not shutil.which("cargo"):
        pytest.skip("Cargo unavailable")
    manifest = tmp_path / "Cargo.toml"
    manifest.write_text(
        '[package]\nname = "empty-probe"\nversion = "0.1.0"\nedition = "2021"\n'
        "[lib]\ndoctest = false\n"
    )
    (tmp_path / "src").mkdir()
    (tmp_path / "src" / "lib.rs").write_text("pub fn value() -> i32 { 1 }\n")
    project = _project(tmp_path, "empty-probe", "rust", "Cargo.toml")
    data, code, report = _run(project, tmp_path, testing.TestRequest(projects=("empty-probe",)))
    assert code != 0, "an unfiltered Rust scope with no cases must not exit successfully"
    assert report["completeness"] == "incomplete"
    scope = report["scopes"][0]
    assert scope["tests"] == []
    assert scope["errors"] == [
        "No test cases discovered; an unfiltered unit scope must observe at least one case"
    ]
    assert report["summary"]["cases"] == 0


def test_filtered_go_no_match_keeps_its_usage_failure(tmp_path):
    if not shutil.which("go"):
        pytest.skip("Go unavailable")
    (tmp_path / "go.mod").write_text("module test.local/empty\n\ngo 1.23\n")
    (tmp_path / "empty.go").write_text("package empty\n\nfunc Value() int { return 1 }\n")
    project = _project(tmp_path, "empty", "go", "go.mod")
    data, code, report = _run(
        project, tmp_path, testing.TestRequest(projects=("empty",), only="TestMissing")
    )
    assert code == 2
    assert report["scopes"][0]["errors"] == ["No test cases match --only"]


def test_unfiltered_go_scope_with_a_recorded_skip_is_not_an_empty_scope(tmp_path):
    # A skipped case is still a discovered case record (unfiltered Python and
    # Kotlin keep the same behavior); the new gate is only for scopes that
    # observed no cases at all.
    if not shutil.which("go"):
        pytest.skip("Go unavailable")
    (tmp_path / "go.mod").write_text("module test.local/skipped\n\ngo 1.23\n")
    (tmp_path / "skipped_test.go").write_text(
        'package skipped\nimport "testing"\nfunc TestSkipped(t *testing.T) { t.Skip("platform") }\n'
    )
    project = _project(tmp_path, "skipped", "go", "go.mod")
    data, code, report = _run(project, tmp_path, testing.TestRequest(projects=("skipped",)))
    assert code == 0
    assert report["completeness"] == "complete"
    scope = report["scopes"][0]
    assert scope["errors"] == []
    assert [case["status"] for case in scope["tests"]] == ["skipped"]
