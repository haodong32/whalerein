"""Transient tool failures must not be confused with test outcomes."""

import json
from pathlib import Path
from types import SimpleNamespace

from conftest import FakeRunner, ok

from repo import testing
from repo.projects import Project
from repo.runners import rust


def _project(tmp_path: Path) -> tuple[Project, Path]:
    manifest = tmp_path / "Cargo.toml"
    manifest.write_text('[package]\nname="sample"\nversion="0.1.0"\n[lib]\ndoctest=false\n')
    return Project("sample", "rust", tmp_path, manifest, tmp_path), manifest


def _artifacts(*names: str) -> str:
    return "\n".join(
        json.dumps(
            {
                "reason": "compiler-artifact",
                "target": {"name": name},
                "profile": {"test": True},
                "executable": name,
            }
        )
        for name in names
    )


def test_rust_build_retries_a_transient_spawn_failure(tmp_path):
    project, _ = _project(tmp_path)
    runner = FakeRunner(
        responses=[
            ok("", returncode=127),
            ok(_artifacts("sample")),
            ok("observed: test\n"),
            ok(
                "test observed ... ok\n"
                "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n"
            ),
        ]
    )
    scope = rust.collect(project, runner, True)
    builds = [call for call in runner.calls if "--no-run" in call[0]]
    assert len(builds) == 2
    assert scope["exit_code"] == 0
    assert scope["completeness"] == "complete"


def test_rust_build_does_not_retry_a_real_failure(tmp_path):
    project, _ = _project(tmp_path)
    runner = FakeRunner(responses=[ok("error: cannot compile", returncode=101)])
    scope = rust.collect(project, runner, True)
    builds = [call for call in runner.calls if "--no-run" in call[0]]
    assert len(builds) == 1
    assert scope["exit_code"] == 101
    assert scope["completeness"] == "incomplete"


def test_rust_empty_listing_marks_the_scope_incomplete(tmp_path):
    project, _ = _project(tmp_path)
    runner = FakeRunner(
        responses=[
            ok(_artifacts("sample")),
            ok("", returncode=1),
            ok(""),
            ok(""),
        ]
    )
    scope = rust.collect(project, runner, True)
    listings = [call for call in runner.calls if "--list" in call[0]]
    assert len(listings) == 2
    assert scope["completeness"] == "incomplete"


def test_runtime_127_does_not_block_later_projects(tmp_path, monkeypatch, out):
    def collector(scope):
        def collect(project, runner, execute, only=None, **options):
            return scope

        return SimpleNamespace(collect=collect)

    monkeypatch.setitem(
        testing.RUNNERS,
        "rust",
        collector(
            {
                "completeness": "incomplete",
                "exit_code": 127,
                "tests": [{"id": "case", "status": "not_run"}],
            }
        ),
    )
    monkeypatch.setitem(
        testing.RUNNERS,
        "go",
        collector(
            {
                "completeness": "complete",
                "exit_code": 0,
                "tests": [{"id": "case", "status": "passed"}],
            }
        ),
    )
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
    assert code == 1
    report = json.loads(Path(data["json"]).read_text())
    scopes = {scope["project"]: scope for scope in report["scopes"]}
    assert scopes["r1"]["completeness"] == "incomplete"
    assert scopes["g1"]["completeness"] == "complete"
    assert [case["status"] for case in scopes["g1"]["tests"]] == ["passed"]
