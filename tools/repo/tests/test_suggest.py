"""`./repo plan` turns a change set into the smallest validation commands."""

import subprocess
from pathlib import Path

from repo import cli, suggest

ROOT = Path(__file__).resolve().parents[3]


def test_docs_only_change_suggests_no_project_commands():
    result = suggest.suggest(ROOT, ["docs/testing.md"])
    assert result["projects"] == []
    assert result["iterate"] == result["final"] == result["integration"] == []


def test_core_change_lists_dependents_and_unit_commands():
    result = suggest.suggest(ROOT, ["crates/core/src/api.rs"])
    assert {"core", "cli"} <= set(result["projects"])
    assert "./repo check core" in result["iterate"]
    assert "./repo test core --coverage" in result["final"]


def test_shared_input_change_collapses_to_bare_commands():
    result = suggest.suggest(ROOT, [".github/workflows/ci.yml"])
    assert result["iterate"] == ["./repo check"]
    assert result["final"] == ["./repo test --coverage"]


def test_doctor_matrix_marks_targets_blocked_by_missing_tools(monkeypatch):
    from types import SimpleNamespace

    from repo import doctor

    def fake_check(runner, spec, timeout=10.0):
        found = spec.name != "docker"
        return {"name": spec.name, "required": True, "found": found, "probe_ok": True}

    monkeypatch.setattr(doctor, "check_tool", fake_check)
    targets = [
        SimpleNamespace(name="chain", kind="integration"),
        SimpleNamespace(name="core", kind="unit", project=SimpleNamespace(kind="go")),
    ]
    data = doctor.run_matrix(None, targets)
    assert data["targets"] == [
        {"target": "chain", "ready": False, "missing": ["docker"]},
        {"target": "core", "ready": True, "missing": []},
    ]
    assert "blocked" in doctor.format_matrix(data)


def test_doctor_matrix_command_rejects_a_target(capsys):
    assert cli.main(["doctor", "core", "--matrix", "--json"]) == 2


def test_request_flow_changes_suggest_chain_and_dsh_changes_native_dsh():
    flow = suggest.suggest(ROOT, ["services/access/internal/requests/store.go"])
    assert flow["integration"] == ["./repo test chain"]
    assert "request flow" in flow["integration_reasons"]["./repo test chain"]
    dsh = suggest.suggest(ROOT, ["host/adapters/dsh/src/lib.rs"])
    assert dsh["integration"] == ["./repo test chain", "./repo test native-dsh"]


def test_changed_integration_case_suggests_its_own_leaf():
    result = suggest.suggest(ROOT, ["tests/integration/cases/test_approval_restart.py"])
    assert "./repo test chain" in result["integration"]


def test_proto_change_adds_protocol_integration_targets():
    result = suggest.suggest(ROOT, ["proto/v1/WIRE.md"])
    assert result["integration"] == ["./repo check proto", "./repo test protocol"]


def test_unregistered_change_reports_a_note():
    result = suggest.suggest(ROOT, ["README.md"])
    assert result["notes"] == [
        "No registered project is affected; review links and run git diff --check."
    ]


def test_platform_and_local_stack_changes_get_actionable_instructions():
    ios = suggest.suggest(ROOT, ["apps/ios/WhaleRein/App/WhaleReinApp.swift"])
    assert not any("No registered project is affected" in note for note in ios["notes"])
    assert any("./repo test ios-unit" in note for note in ios["notes"])

    stack = suggest.suggest(ROOT, ["tools/ios-stack/ios_stack.py"])
    assert stack["projects"] == ["repo"]
    assert "./repo test repo --coverage" in stack["final"]
    assert not any("No registered project is affected" in note for note in stack["notes"])


def test_working_paths_include_committed_staged_and_untracked(tmp_path):
    def git(*args):
        subprocess.run(
            ["git", "-c", "user.name=t", "-c", "user.email=t@example.test", *args],
            cwd=tmp_path,
            check=True,
            capture_output=True,
        )

    git("init", "-b", "main")
    (tmp_path / "base.txt").write_text("base")
    git("add", ".")
    git("commit", "-m", "base")
    git("switch", "-c", "feature")
    (tmp_path / "committed.txt").write_text("a")
    git("add", ".")
    git("commit", "-m", "feature")
    (tmp_path / "base.txt").write_text("edited")
    (tmp_path / "untracked.txt").write_text("u")
    assert suggest.working_paths(tmp_path, "main") == [
        "base.txt",
        "committed.txt",
        "untracked.txt",
    ]


def test_plan_command_prints_json(monkeypatch, capsys):
    monkeypatch.setattr(suggest, "working_paths", lambda root, base: ["apps/cli/src/main.rs"])
    assert cli.main(["plan", "--json"]) == 0
    assert '"./repo check cli"' in capsys.readouterr().out
