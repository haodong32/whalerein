"""Hub snapshot runs must honor the documented CLI contract and report failures."""

import json
from pathlib import Path

import pytest
from conftest import result

from repo import cli


def _summary(tests, *, failed=0, skipped=0):
    counts = {
        "tests": tests,
        "failed": failed,
        "passed": tests - failed - skipped,
        "cancelled": 0,
        "skipped": skipped,
        "todo": 0,
        "topLevel": tests,
        "suites": 0 if tests == 0 else 1,
    }
    return [
        {
            "summary": True,
            "file": "/worktree/host/desktop/ui/test/snapshots/index.test.mjs",
            "counts": counts,
        },
        {"summary": True, "counts": counts},
    ]


def _install_runner(monkeypatch, *, returncode=0, stdout="", stderr="", events=None, missing=False):
    calls = []

    def run(self, argv, cwd, *, env=None, timeout=None, check=False, quiet=False):
        arguments = tuple(str(part) for part in argv)
        calls.append({"argv": arguments, "cwd": str(cwd), "env": dict(env or {})})
        if events is not None:
            destination = None
            for index, argument in enumerate(arguments):
                if (
                    argument == "--test-reporter-destination"
                    and index + 1 < len(arguments)
                    and arguments[index + 1] != "stdout"
                ):
                    destination = Path(arguments[index + 1])
            if destination is not None:
                destination.write_text(
                    "".join(json.dumps(event) + "\n" for event in events), encoding="utf-8"
                )
        return result(
            arguments, returncode=returncode, stdout=stdout, stderr=stderr, missing=missing
        )

    monkeypatch.setattr(cli, "find_root", lambda: Path.cwd())
    monkeypatch.setattr(cli, "load_projects", lambda root: [])
    monkeypatch.setattr(cli.Runner, "run", run)
    return calls


def test_hub_snapshot_only_without_matches_fails(monkeypatch, capsys, tmp_path):
    monkeypatch.chdir(tmp_path)
    monkeypatch.delenv("RECORD_SNAPSHOTS", raising=False)
    calls = _install_runner(monkeypatch, events=_summary(0))

    code = cli.main(["test", "hub-snapshot", "--only", "no-such-snapshot", "--json"])

    captured = capsys.readouterr()
    payload = json.loads(captured.out)
    assert code == 2
    assert payload["error"]["message"] == "No test cases match --only"
    assert "no-such-snapshot" in captured.err
    assert len(calls) == 1

    # Node --test-name-pattern also reports all non-matching tests as skipped
    # (`tests > 0, passed == 0, failed == 0`).
    _install_runner(monkeypatch, events=_summary(14, skipped=14))
    assert cli.main(["test", "hub-snapshot", "--only", "no-such-snapshot", "--json"]) == 2
    capsys.readouterr()


def test_hub_snapshot_only_is_literal_and_forces_exit(monkeypatch, capsys, tmp_path):
    monkeypatch.chdir(tmp_path)
    monkeypatch.delenv("RECORD_SNAPSHOTS", raising=False)
    calls = _install_runner(monkeypatch, events=_summary(2))

    code = cli.main(["test", "hub-snapshot", "--only", "settings/(cloud|standalone)", "--json"])
    assert code == 0

    arguments = calls[0]["argv"]
    pattern = arguments[arguments.index("--test-name-pattern") + 1]
    assert pattern == r"settings/\(cloud\|standalone\)"
    assert "--test-force-exit" in arguments


def test_hub_snapshot_without_cases_does_not_pass(monkeypatch, capsys, tmp_path):
    monkeypatch.chdir(tmp_path)
    monkeypatch.delenv("RECORD_SNAPSHOTS", raising=False)
    _install_runner(monkeypatch, events=_summary(0))

    code = cli.main(["test", "hub-snapshot", "--json"])

    captured = capsys.readouterr()
    assert code == 1
    assert "no test cases" in captured.err.lower()


@pytest.mark.parametrize(
    "arguments",
    [["--list"], ["--list", "--only", "settings/cloud-ready"]],
)
def test_hub_snapshot_list_is_rejected_without_executing(monkeypatch, capsys, tmp_path, arguments):
    monkeypatch.chdir(tmp_path)
    calls = _install_runner(monkeypatch, events=_summary(1))

    code = cli.main(["test", "hub-snapshot", *arguments, "--json"])

    captured = capsys.readouterr()
    payload = json.loads(captured.out)
    assert code == 2
    assert payload["error"]["code"] == "usage_error"
    assert "--list" in payload["error"]["message"]
    assert calls == []


@pytest.mark.parametrize(
    "arguments",
    [
        ["--output", "OUTPUT"],
        ["--coverage"],
        ["--parallel", "2"],
        ["--integration-timeout", "30"],
    ],
)
def test_hub_snapshot_rejects_options_it_cannot_honor(monkeypatch, capsys, tmp_path, arguments):
    monkeypatch.chdir(tmp_path)
    arguments = [str(tmp_path / "out") if value == "OUTPUT" else value for value in arguments]
    calls = _install_runner(monkeypatch, events=_summary(1))

    code = cli.main(["test", "hub-snapshot", *arguments, "--json"])

    captured = capsys.readouterr()
    payload = json.loads(captured.out)
    assert code == 2
    assert payload["error"]["code"] == "usage_error"
    assert "hub-snapshot supports --only and --record" in payload["error"]["message"]
    assert calls == []


def test_hub_snapshot_failure_surfaces_the_node_diagnostic(monkeypatch, capsys, tmp_path):
    monkeypatch.chdir(tmp_path)
    monkeypatch.delenv("RECORD_SNAPSHOTS", raising=False)
    diagnostic = (
        "  \u2716 settings/cloud-ready__narrow_light\n"
        "AssertionError: Missing Hub snapshot reference for "
        "hub/hub-01-settings/screen/settings/cloud-ready__narrow_light.\n"
    )
    _install_runner(
        monkeypatch,
        returncode=1,
        stdout=diagnostic,
        events=_summary(1, failed=1),
    )

    code = cli.main(
        ["test", "hub-snapshot", "--only", "settings/cloud-ready__narrow_light", "--json"]
    )

    captured = capsys.readouterr()
    assert code == 1
    assert "Missing Hub snapshot reference" in captured.err


@pytest.mark.parametrize(
    ("environment", "arguments", "expected"),
    [
        ({"RECORD_SNAPSHOTS": "1"}, [], "1"),
        ({"RECORD_SNAPSHOTS": "yes"}, [], "1"),
        ({"RECORD_SNAPSHOTS": "true"}, [], "1"),
        ({}, ["--record"], "1"),
    ],
)
def test_hub_snapshot_record_mode_accepts_flag_and_truthy_environment(
    monkeypatch, capsys, tmp_path, environment, arguments, expected
):
    monkeypatch.chdir(tmp_path)
    for name in ("RECORD_SNAPSHOTS", "WHALEREIN_SNAPSHOT_RECORD"):
        monkeypatch.delenv(name, raising=False)
    for name, value in environment.items():
        monkeypatch.setenv(name, value)
    calls = _install_runner(monkeypatch, events=_summary(1))

    code = cli.main(
        ["test", "hub-snapshot", "--only", "settings/cloud-ready", *arguments, "--json"]
    )
    assert code == 0

    assert calls[0]["env"].get("WHALEREIN_SNAPSHOT_RECORD") == expected


def test_hub_snapshot_missing_node_is_a_prerequisite_error(monkeypatch, capsys, tmp_path):
    monkeypatch.chdir(tmp_path)
    monkeypatch.delenv("RECORD_SNAPSHOTS", raising=False)
    _install_runner(monkeypatch, returncode=127, missing=True)

    code = cli.main(["test", "hub-snapshot", "--json"])

    captured = capsys.readouterr()
    payload = json.loads(captured.out)
    assert code == 3
    assert payload["error"]["code"] == "tool_missing"
    assert "required tool not found: node" in captured.err
    assert payload["data"]["returncode"] == 127


@pytest.mark.parametrize("returncode", [124, 143, 137, 2])
def test_hub_snapshot_maps_native_failures_to_documented_exit_codes(
    monkeypatch, capsys, tmp_path, returncode
):
    monkeypatch.chdir(tmp_path)
    monkeypatch.delenv("RECORD_SNAPSHOTS", raising=False)
    _install_runner(monkeypatch, returncode=returncode, stderr=f"node terminated with {returncode}")

    code = cli.main(["test", "hub-snapshot", "--json"])

    captured = capsys.readouterr()
    payload = json.loads(captured.out)
    assert code == 1
    assert payload["error"]["code"] == "command_failed"
    assert payload["data"]["returncode"] == returncode
    assert f"node terminated with {returncode}" in captured.err


def test_hub_snapshot_missing_chromium_is_a_prerequisite_error(monkeypatch, capsys, tmp_path):
    monkeypatch.chdir(tmp_path)
    monkeypatch.delenv("RECORD_SNAPSHOTS", raising=False)
    diagnostic = (
        "browserType.launch: Executable doesn't exist at "
        "/tmp/ms-playwright/chromium_headless_shell-1255/chrome-headless-shell\n"
        "Looks like Playwright was just installed or updated.\n"
    )
    _install_runner(monkeypatch, returncode=1, stderr=diagnostic)

    code = cli.main(["test", "hub-snapshot", "--only", "settings/cloud-ready", "--json"])

    captured = capsys.readouterr()
    payload = json.loads(captured.out)
    assert code == 3
    assert payload["error"]["code"] == "tool_missing"
    assert "Playwright Chromium is not installed" in captured.err
    assert "playwright install chromium" in captured.err


def test_hub_snapshot_missing_playwright_package_is_a_prerequisite_error(
    monkeypatch, capsys, tmp_path
):
    monkeypatch.chdir(tmp_path)
    monkeypatch.delenv("RECORD_SNAPSHOTS", raising=False)
    diagnostic = (
        "Error [ERR_MODULE_NOT_FOUND]: Cannot find package '@playwright/test' imported from "
        "test/snapshots/index.test.mjs\n"
    )
    _install_runner(monkeypatch, returncode=1, stderr=diagnostic)

    code = cli.main(["test", "hub-snapshot", "--json"])

    captured = capsys.readouterr()
    payload = json.loads(captured.out)
    assert code == 3
    assert payload["error"]["code"] == "tool_missing"
    assert "pnpm install --frozen-lockfile" in captured.err


def test_bug50_hub_snapshot_gallery_render_failure_does_not_mask_exit_code(
    monkeypatch, capsys, tmp_path
):
    from repo.reports import snapshot_html

    monkeypatch.chdir(tmp_path)
    monkeypatch.delenv("RECORD_SNAPSHOTS", raising=False)

    def fail_render(*args, **kwargs):
        raise OSError("disk full")

    monkeypatch.setattr(snapshot_html, "render", fail_render)

    # Interrupted run (130) must preserve exit code 130 and log render error.
    _install_runner(monkeypatch, returncode=130, stderr="interrupted")
    code_130 = cli.main(["test", "hub-snapshot", "--json"])
    captured_130 = capsys.readouterr()
    assert code_130 == 130
    assert "disk full" in captured_130.err

    # Unmatched --only (2) must preserve exit code 2 and log render error.
    _install_runner(monkeypatch, returncode=0, events=_summary(0))
    code_2 = cli.main(["test", "hub-snapshot", "--only", "no-such-snapshot", "--json"])
    captured_2 = capsys.readouterr()
    assert code_2 == 2
    assert "disk full" in captured_2.err
