"""Selection happens before native test bodies execute."""

import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

import pytest
from conftest import collect

from repo.output import Output
from repo.process import Runner
from repo.projects import Project


def test_node_selection_does_not_execute_unselected_bodies(tmp_path):
    if not shutil.which("node"):
        pytest.skip("node unavailable")
    directory = tmp_path / "test"
    directory.mkdir()
    (directory / "one.test.js").write_text(
        "const {test}=require('node:test');"
        "test('chosen [literal]',()=>{});"
        "test('other',()=>{throw Error('must not execute')});"
    )
    (directory / "two.test.js").write_text(
        "const {test}=require('node:test');"
        "test('unselected',()=>{throw Error('must not execute')});"
    )
    project = Project("sample", "node", tmp_path, tmp_path / "package.json", tmp_path)
    scope = collect(project, Runner(Output(quiet=True)), True, only="chosen [literal]")
    assert scope["exit_code"] == 0
    assert scope["completeness"] == "complete"
    assert len(scope["tests"]) == 1
    assert scope["tests"][0]["status"] == "passed"
    assert "chosen [literal]" in scope["tests"][0]["id"]
    empty = collect(project, Runner(Output(quiet=True)), True, only="missing")
    assert empty["tests"] == []


def test_pytest_selection_excludes_unselected_fixture(tmp_path):
    (tmp_path / "test_sample.py").write_text(
        "import pytest\n"
        "@pytest.fixture\ndef forbidden():\n    raise AssertionError('must not execute')\n"
        "def test_other(forbidden): pass\n"
        "def test_chosen(): pass\n"
    )
    destination = tmp_path / "report.json"
    source = Path(__file__).resolve().parents[1] / "src"
    result = subprocess.run(
        [sys.executable, "-m", "pytest", "-p", "repo.pytest_report", "-q", str(tmp_path)],
        cwd=tmp_path,
        env={
            **os.environ,
            "PYTHONPATH": str(source),
            "WHALEREIN_TEST_ONLY": "test_chosen",
            "WHALEREIN_TEST_REPORT": str(destination),
        },
        capture_output=True,
        text=True,
        timeout=20,
    )
    assert result.returncode == 0, result.stderr
    cases = json.loads(destination.read_text())["tests"]
    assert len(cases) == 1
    assert cases[0]["id"].endswith("::test_chosen")
    assert cases[0]["status"] == "passed"


@pytest.mark.parametrize(
    "only",
    ["TestChosen", "test.local/sample::TestParent/chosen"],
    ids=["top-level-name", "fully-qualified-child"],
)
def test_go_selection_excludes_other_tests(tmp_path, only):
    if not shutil.which("go"):
        pytest.skip("Go unavailable")
    (tmp_path / "go.mod").write_text("module test.local/sample\n\ngo 1.23\n")
    (tmp_path / "sample_test.go").write_text(
        'package sample\nimport "testing"\n'
        "func TestChosen(t *testing.T) {}\n"
        'func TestOther(t *testing.T) { t.Fatal("must not execute") }\n'
        "func TestParent(t *testing.T) {\n"
        't.Run("chosen",func(t *testing.T) {});\n'
        't.Run("other",func(t *testing.T) {t.Fatal("must not execute")})\n}\n'
    )
    project = Project("sample", "go", tmp_path, tmp_path / "go.mod", tmp_path)
    scope = collect(project, Runner(Output(quiet=True)), True, only=only)
    assert scope["exit_code"] == 0
    assert all(case["status"] == "passed" for case in scope["tests"])
    assert any(only in case["id"] for case in scope["tests"])
    assert not any("Other" in case["id"] or "/other" in case["id"] for case in scope["tests"])


def test_rust_selection_does_not_execute_unselected_tests(tmp_path):
    if not shutil.which("cargo"):
        pytest.skip("Cargo unavailable")
    from repo.runners.rust import collect as collect_rust

    (tmp_path / "Cargo.toml").write_text(
        '[package]\nname="selection-probe"\nversion="0.1.0"\nedition="2021"\n[lib]\ndoctest=false\n'
    )
    (tmp_path / "src").mkdir()
    (tmp_path / "src/lib.rs").write_text(
        "#[test] fn chosen_one() {}\n#[test] fn chosen_two() {}\n"
        '#[test] fn other() {panic!("must not execute");}\n'
    )
    project = Project("sample", "rust", tmp_path, tmp_path / "Cargo.toml", tmp_path)
    scope = collect_rust(project, Runner(Output(quiet=True)), True, only="chosen_")
    assert scope["exit_code"] == 0
    assert scope["completeness"] == "complete"
    assert len(scope["tests"]) == 2
    assert all(case["status"] == "passed" for case in scope["tests"])


def test_node_identity_survives_line_changes_and_names_nested_cases(tmp_path):
    from repo.runners.node import collect

    directory = tmp_path / "test"
    directory.mkdir()
    source = directory / "stable.test.js"
    body = "const {describe,it}=require('node:test');describe('parent',()=>{it('child',()=>{})});"
    source.write_text(body)
    project = Project("sample", "node", tmp_path, tmp_path / "package.json", tmp_path)
    runner = Runner(Output(quiet=True))
    first = collect(project, runner, True)
    source.write_text("\n\n" + body)
    second = collect(project, runner, True)
    assert [c["id"] for c in first["tests"]] == [c["id"] for c in second["tests"]]
    assert any("parent/child" in c["id"] for c in first["tests"])
    identity = next(c["id"] for c in first["tests"] if "parent/child" in c["id"])
    selected = collect(project, runner, True, only=identity)
    assert selected["exit_code"] == 0
    assert any(c["id"] == identity for c in selected["tests"])


def test_bug46_node_only_matches_relative_posix_and_preserves_other_files(tmp_path):
    from conftest import result as make_result

    from repo.runners.node import collect as collect_node

    # Parent directory intentionally contains "fix" so matching against full OS
    # paths would falsely treat every test file as a path match.
    project_root = tmp_path / "fix-worktree"
    test_dir = project_root / "test"
    test_dir.mkdir(parents=True)
    alpha = test_dir / "alpha.test.js"
    beta = test_dir / "beta.test.js"
    alpha.write_text("const {test}=require('node:test');test('c',()=>{});")
    beta.write_text("const {test}=require('node:test');test('alpha case',()=>{});")
    project = Project("sample", "node", project_root, project_root / "package.json", project_root)

    class SpyRunner:
        def __init__(self):
            self.calls = []

        def run(self, argv, cwd, **kwargs):
            self.calls.append(list(argv))
            summary = {
                "summary": True,
                "counts": {
                    "tests": 0,
                    "passed": 0,
                    "failed": 0,
                    "skipped": 0,
                    "todo": 0,
                    "cancelled": 0,
                },
            }
            return make_result(argv, stdout=json.dumps(summary) + "\n")

    # (a) `only="fix"` must not match the ancestor directory name "fix-worktree";
    #     it must pass `--test-name-pattern` to Node.
    spy_fix = SpyRunner()
    collect_node(project, spy_fix, True, only="fix")
    assert len(spy_fix.calls) == 1
    assert "--test-name-pattern" in spy_fix.calls[0], spy_fix.calls[0]

    # (b) `only="alpha"` matches `test/alpha.test.js` by path, and must STILL
    #     inspect `test/beta.test.js` with `--test-name-pattern`.
    spy_alpha = SpyRunner()
    collect_node(project, spy_alpha, True, only="alpha")
    beta_calls = [argv for argv in spy_alpha.calls if str(beta) in argv]
    assert len(beta_calls) == 1, spy_alpha.calls
    assert "--test-name-pattern" in beta_calls[0], beta_calls[0]
    alpha_calls = [argv for argv in spy_alpha.calls if str(alpha) in argv]
    assert len(alpha_calls) == 1, spy_alpha.calls
    assert "--test-name-pattern" not in alpha_calls[0], alpha_calls[0]

    # (c) `only="fix-worktree::c"` must NOT match outside project.path, while
    #     `only="test/alpha.test.js::c"` matches POSIX relative paths even if
    #     OS paths use backslashes.
    spy_outside = SpyRunner()
    outside_scope = collect_node(project, spy_outside, True, only="fix-worktree::c")
    assert spy_outside.calls == []
    assert outside_scope["tests"] == []
    assert outside_scope["completeness"] == "complete"

    if shutil.which("node"):
        real_scope = collect_node(
            project, Runner(Output(quiet=True)), True, only="test/alpha.test.js::c"
        )
        assert real_scope["exit_code"] == 0
        assert [c["id"] for c in real_scope["tests"]] == ["test/alpha.test.js::c"]
