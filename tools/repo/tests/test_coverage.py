import pytest

from repo.runners.coverage import (
    extract_json,
    parse_go_coverprofile,
    parse_llvm_cov_json,
)

GO_PROFILE = """mode: set
example.com/a/pkg/a.go:1.1,1.10 2 1
example.com/a/pkg/a.go:2.1,2.10 2 0
example.com/a/other/b.go:1.1,1.10 1 1
"""


def test_parser_extracts_package_coverage_from_go_coverprofile():
    parsed = parse_go_coverprofile(GO_PROFILE)
    assert parsed["example.com/a/pkg"] == {"covered": 2, "total": 4}
    assert parsed["example.com/a/other"] == {"covered": 1, "total": 1}
    assert parse_go_coverprofile("mode: set\nbad line") == {}


def test_parser_extracts_line_coverage_from_llvm_json():
    data = {"data": [{"totals": {"lines": {"covered": 8, "count": 10, "percent": 80.0}}}]}
    assert parse_llvm_cov_json(data) == (8, 10, 80.0)
    with pytest.raises(ValueError):
        parse_llvm_cov_json({})
    with pytest.raises(ValueError):
        parse_llvm_cov_json({"data": []})
    data = {"data": [{"totals": {"lines": {"covered": 1, "count": 2}}}]}
    assert parse_llvm_cov_json(data)[2] == 50.0


def test_json_extractor_finds_payload_after_tool_output():
    assert extract_json('warning\n{"a": 1}\n') == {"a": 1}
    assert extract_json("[1,2]") == [1, 2]
    with pytest.raises(ValueError):
        extract_json("")
    with pytest.raises(ValueError):
        extract_json("no json")
    with pytest.raises(ValueError):
        extract_json("{bad")


def test_bug47_zero_line_and_empty_coverage_fails_gate(tmp_path):
    import json

    from conftest import result as make_result

    from repo.projects import Project
    from repo.runners import go as go_runner
    from repo.runners import python as python_runner
    from repo.runners.coverage import CoverageResult

    # 1. CoverageResult.ok must be False when percent is None or total <= 0.
    assert (
        CoverageResult("core", "rust", "crates/core", covered=0, total=0, percent=None).ok is False
    )
    assert (
        CoverageResult("repo", "python", "tools/repo", covered=0, total=0, percent=100.0).ok
        is False
    )

    # 2. parse_llvm_cov_json must reject zero-line coverage payloads.
    with pytest.raises(ValueError):
        parse_llvm_cov_json({"data": [{"totals": {"lines": {"covered": 0, "count": 0}}}]})

    # 3. python.collect with num_statements=0, percent_covered=100.0 must fail.
    py_project = Project(
        "repo", "python", tmp_path, tmp_path / "pyproject.toml", tmp_path, coverage_source="repo"
    )

    class FakePyRunner:
        def run(self, argv, cwd, **kwargs):
            for arg in argv:
                if str(arg).startswith("--cov-report=json:"):
                    cov_path = str(arg).split(":", 1)[1]
                    with open(cov_path, "w", encoding="utf-8") as handle:
                        json.dump(
                            {
                                "totals": {
                                    "num_statements": 0,
                                    "covered_lines": 0,
                                    "percent_covered": 100.0,
                                }
                            },
                            handle,
                        )
            return make_result(argv, returncode=0)

    py_scope = python_runner.collect(py_project, FakePyRunner(), execute=True, coverage=True)
    assert len(py_scope["coverage"]) == 1
    assert py_scope["coverage"][0]["ok"] is False

    # 4. go.collect with a /proto/-only coverprofile must emit a failing entry.
    go_project = Project("access", "go", tmp_path, tmp_path / "go.mod", tmp_path)

    class FakeGoRunner:
        def run(self, argv, cwd, **kwargs):
            for arg in argv:
                if str(arg).startswith("-coverprofile="):
                    profile_path = str(arg).split("=", 1)[1]
                    with open(profile_path, "w", encoding="utf-8") as handle:
                        handle.write("mode: set\nexample.com/a/proto/v1/a.pb.go:1.1,1.10 2 1\n")
            return make_result(argv, returncode=0)

    go_scope = go_runner.collect(go_project, FakeGoRunner(), execute=True, coverage=True)
    assert len(go_scope["coverage"]) == 1
    assert go_scope["coverage"][0]["ok"] is False
